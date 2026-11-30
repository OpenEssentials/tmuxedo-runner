//! Build script: the optional libvpx encoder for live view (feature `vpx`,
//! docs/design/live-view.md §3.2, D-LV8). Without the feature, or where
//! pkg-config cannot find libvpx, nothing is built and live view sends still
//! pictures; the runner builds the same everywhere else.
//!
//! `TMUXEDO_REQUIRE_VPX=1` turns that quiet fallback into a build failure, so
//! a release cannot ship stills-only by accident (runner/Dockerfile.downloads
//! sets it).

fn main() {
    println!("cargo::rustc-check-cfg=cfg(tmuxedo_vpx)");
    println!("cargo::rerun-if-env-changed=TMUXEDO_REQUIRE_VPX");
    #[cfg(feature = "vpx")]
    vpx();
    #[cfg(not(feature = "vpx"))]
    if require_vpx() {
        panic!("TMUXEDO_REQUIRE_VPX=1 but the `vpx` feature is off: build with --features vpx");
    }
}

fn require_vpx() -> bool {
    std::env::var_os("TMUXEDO_REQUIRE_VPX").is_some_and(|v| v == "1")
}

#[cfg(feature = "vpx")]
fn vpx() {
    println!("cargo::rerun-if-changed=csrc/vpx_shim.c");
    let lib = match pkg_config::Config::new().atleast_version("1.8").probe("vpx") {
        Ok(lib) => lib,
        Err(e) if require_vpx() => {
            panic!("TMUXEDO_REQUIRE_VPX=1 but libvpx >= 1.8 was not found by pkg-config: {e}");
        }
        Err(e) => {
            println!("cargo::warning=libvpx not found ({e}); live view sends still pictures only");
            return;
        }
    };
    let mut b = cc::Build::new();
    b.file("csrc/vpx_shim.c");
    for p in &lib.include_paths {
        b.include(p);
    }
    b.compile("tmuxedo_vpx_shim");
    println!("cargo::rustc-cfg=tmuxedo_vpx");
}
