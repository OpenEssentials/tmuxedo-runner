/*
 * The runner's libvpx encoder shim (docs/design/live-view.md §3.2, D-LV8):
 * VP8/VP9 in software for live view when no platform H.264 encoder exists.
 * Built only with the `vpx` cargo feature and only where pkg-config finds
 * libvpx (build.rs). The structs are libvpx's own, compiled against its
 * headers, so the Rust side never depends on their layout.
 *
 * libvpx is BSD-licensed (with a royalty-free patent grant).
 */
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <vpx/vpx_encoder.h>
#include <vpx/vp8cx.h>

typedef struct {
  vpx_codec_ctx_t ctx;
  vpx_image_t img;
  unsigned w, h;
} tmx_vpx;

typedef void (*tmx_sink)(void *user, const uint8_t *data, size_t len, int key);

/* vp9 = 0 for VP8, 1 for VP9. Timestamps are in milliseconds. NULL on any failure. */
tmx_vpx *tmx_vpx_open(int vp9, unsigned w, unsigned h, unsigned fps, unsigned kbps) {
  vpx_codec_iface_t *iface = vp9 ? vpx_codec_vp9_cx() : vpx_codec_vp8_cx();
  vpx_codec_enc_cfg_t cfg;
  if (!iface || w == 0 || h == 0 || vpx_codec_enc_config_default(iface, &cfg, 0) != VPX_CODEC_OK) return NULL;
  cfg.g_w = w;
  cfg.g_h = h;
  cfg.g_timebase.num = 1;
  cfg.g_timebase.den = 1000;
  cfg.g_threads = 1;
  cfg.g_lag_in_frames = 0;
  cfg.g_error_resilient = VPX_ERROR_RESILIENT_DEFAULT;
  cfg.rc_end_usage = VPX_CBR;
  cfg.rc_target_bitrate = kbps ? kbps : 500;
  cfg.kf_mode = VPX_KF_AUTO;
  cfg.kf_max_dist = fps ? fps * 10 : 50;
  tmx_vpx *e = calloc(1, sizeof *e);
  if (!e) return NULL;
  if (vpx_codec_enc_init(&e->ctx, iface, &cfg, 0) != VPX_CODEC_OK) {
    free(e);
    return NULL;
  }
  /* Real time: the fastest speed each codec offers. */
  vpx_codec_control(&e->ctx, VP8E_SET_CPUUSED, vp9 ? 8 : 16);
  if (!vpx_img_alloc(&e->img, VPX_IMG_FMT_I420, w, h, 16)) {
    vpx_codec_destroy(&e->ctx);
    free(e);
    return NULL;
  }
  e->w = w;
  e->h = h;
  return e;
}

/*
 * Encode one I420 picture: y is w*h, u and v are ((w+1)/2)*((h+1)/2), rows
 * packed. Every packet goes to sink. Returns 0, or -1 when libvpx fails.
 */
int tmx_vpx_encode(tmx_vpx *e, const uint8_t *y, const uint8_t *u, const uint8_t *v, int64_t pts_ms,
                   int force_key, tmx_sink sink, void *user) {
  unsigned cw = (e->w + 1) / 2, ch = (e->h + 1) / 2;
  for (unsigned r = 0; r < e->h; r++) memcpy(e->img.planes[VPX_PLANE_Y] + r * e->img.stride[VPX_PLANE_Y], y + r * e->w, e->w);
  for (unsigned r = 0; r < ch; r++) {
    memcpy(e->img.planes[VPX_PLANE_U] + r * e->img.stride[VPX_PLANE_U], u + r * cw, cw);
    memcpy(e->img.planes[VPX_PLANE_V] + r * e->img.stride[VPX_PLANE_V], v + r * cw, cw);
  }
  vpx_enc_frame_flags_t flags = force_key ? VPX_EFLAG_FORCE_KF : 0;
  if (vpx_codec_encode(&e->ctx, &e->img, pts_ms, 1, flags, VPX_DL_REALTIME) != VPX_CODEC_OK) return -1;
  vpx_codec_iter_t it = NULL;
  const vpx_codec_cx_pkt_t *p;
  while ((p = vpx_codec_get_cx_data(&e->ctx, &it)) != NULL) {
    if (p->kind == VPX_CODEC_CX_FRAME_PKT) {
      sink(user, p->data.frame.buf, p->data.frame.sz, (p->data.frame.flags & VPX_FRAME_IS_KEY) != 0);
    }
  }
  return 0;
}

void tmx_vpx_close(tmx_vpx *e) {
  if (!e) return;
  vpx_img_free(&e->img);
  vpx_codec_destroy(&e->ctx);
  free(e);
}
