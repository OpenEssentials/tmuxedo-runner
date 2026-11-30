//! SSH keys held by a TPM 2.0 (docs/design/secrets-and-env.md §6a.1), spoken
//! to directly through the kernel's resource-managed character device
//! (`/dev/tpmrm0`): no system TPM library is linked, so the static release
//! builds carry it too.
//!
//! A key is an ECDSA P-256 signing key that is a *primary* object of the
//! owner hierarchy: the TPM derives it from its owner seed and the key's
//! template, whose `unique` field holds 32 random bytes the runner keeps
//! sealed to its own key (`<id>.tpm` in the key folder). The private half is
//! made inside the TPM each time it is needed and never leaves it; there is
//! no key file, wrapped or not. The salt alone is useless without this TPM,
//! and the TPM alone cannot recreate the key without the salt. Clearing the
//! TPM's owner hierarchy loses the key (a new one is generated).
//!
//! `TMUXEDO_TPM_DEVICE` names another device or a Unix socket that speaks the
//! raw TPM command stream (a software TPM in tests).

use super::sshwire as w;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

const ST_NO_SESSIONS: u16 = 0x8001;
const ST_SESSIONS: u16 = 0x8002;
const ST_HASHCHECK: u16 = 0x8024;
const CC_CREATE_PRIMARY: u32 = 0x0131;
const CC_SIGN: u32 = 0x015D;
const CC_FLUSH_CONTEXT: u32 = 0x0165;
const RH_OWNER: u32 = 0x4000_0001;
const RH_NULL: u32 = 0x4000_0007;
const RS_PW: u32 = 0x4000_0009;
const ALG_ECC: u16 = 0x0023;
const ALG_SHA256: u16 = 0x000B;
const ALG_NULL: u16 = 0x0010;
const ALG_ECDSA: u16 = 0x0018;
const ECC_NIST_P256: u16 = 0x0003;
/// fixedTPM | fixedParent | sensitiveDataOrigin | userWithAuth | noDA | sign.
const KEY_ATTRS: u32 = (1 << 1) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 10) | (1 << 18);
/// TPM_RC_RETRY, TPM_RC_YIELDED, TPM_RC_TESTING: ask again.
const RC_AGAIN: [u32; 3] = [0x0922, 0x0908, 0x090A];

/// Where the TPM is: `TMUXEDO_TPM_DEVICE`, else the kernel's resource manager.
pub fn device() -> PathBuf {
    tmuxedo_holder::env_var("TPM_DEVICE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/dev/tpmrm0"))
}

/// Is there a TPM to try?
pub fn present() -> bool {
    device().exists()
}

enum Io {
    Dev(std::fs::File),
    #[cfg(unix)]
    Sock(UnixStream),
}

/// One open connection to the TPM.
pub struct Tpm {
    io: Io,
}

fn put_u16(o: &mut Vec<u8>, v: u16) {
    o.extend_from_slice(&v.to_be_bytes());
}
fn put_u32(o: &mut Vec<u8>, v: u32) {
    o.extend_from_slice(&v.to_be_bytes());
}
fn put_b(o: &mut Vec<u8>, b: &[u8]) {
    put_u16(o, b.len() as u16);
    o.extend_from_slice(b);
}

/// Big-endian reader over a TPM response.
struct R<'a>(&'a [u8]);
impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.0.len() < n {
            return Err("short TPM response".into());
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn b(&mut self) -> Result<&'a [u8], String> {
        let n = self.u16()? as usize;
        self.take(n)
    }
}

/// The key's public template; `salt` makes it this key and no other.
fn template(salt: &[u8]) -> Vec<u8> {
    let mut t = vec![];
    put_u16(&mut t, ALG_ECC);
    put_u16(&mut t, ALG_SHA256);
    put_u32(&mut t, KEY_ATTRS);
    put_b(&mut t, &[]); // authPolicy
    put_u16(&mut t, ALG_NULL); // symmetric
    put_u16(&mut t, ALG_ECDSA); // scheme
    put_u16(&mut t, ALG_SHA256);
    put_u16(&mut t, ECC_NIST_P256);
    put_u16(&mut t, ALG_NULL); // kdf
    put_b(&mut t, salt); // unique.x
    put_b(&mut t, &[]); // unique.y
    t
}

/// The empty-password authorisation area (one session).
fn pw_auth(o: &mut Vec<u8>) {
    put_u32(o, 9);
    put_u32(o, RS_PW);
    put_b(o, &[]); // nonce
    o.push(0); // attributes
    put_b(o, &[]); // hmac (empty password)
}

fn command(tag: u16, cc: u32, body: &[u8]) -> Vec<u8> {
    let mut c = vec![];
    put_u16(&mut c, tag);
    put_u32(&mut c, (10 + body.len()) as u32);
    put_u32(&mut c, cc);
    c.extend_from_slice(body);
    c
}

/// A 32-byte coordinate (the TPM may drop leading zeros).
fn coord(b: &[u8]) -> Result<[u8; 32], String> {
    if b.len() > 32 {
        return Err("bad TPM coordinate".into());
    }
    let mut out = [0u8; 32];
    out[32 - b.len()..].copy_from_slice(b);
    Ok(out)
}

/// One command out, its response back. The kernel device answers in one
/// read; a socket may take several.
fn exchange<T: Read + Write>(io: &mut T, cmd: &[u8]) -> Result<Vec<u8>, String> {
    io.write_all(cmd).map_err(|e| format!("TPM write: {e}"))?;
    let mut buf = vec![0u8; 4096];
    let mut got = 0;
    loop {
        let n = io.read(&mut buf[got..]).map_err(|e| format!("TPM read: {e}"))?;
        if n == 0 {
            return Err("TPM closed the connection".into());
        }
        got += n;
        if got >= 10 {
            let size = u32::from_be_bytes(buf[2..6].try_into().unwrap()) as usize;
            if !(10..=buf.len()).contains(&size) {
                return Err("bad TPM response size".into());
            }
            if got >= size {
                buf.truncate(size);
                return Ok(buf);
            }
        }
    }
}

impl Tpm {
    pub fn open() -> Result<Tpm, String> {
        let path = device();
        let io = match std::fs::metadata(&path) {
            #[cfg(unix)]
            Ok(m) if std::os::unix::fs::FileTypeExt::is_socket(&m.file_type()) => {
                let s = UnixStream::connect(&path).map_err(|e| format!("TPM socket: {e}"))?;
                let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
                Io::Sock(s)
            }
            _ => Io::Dev(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .map_err(|e| format!("{}: {e}", path.display()))?,
            ),
        };
        Ok(Tpm { io })
    }

    fn exchange(&mut self, cmd: &[u8]) -> Result<Vec<u8>, String> {
        match &mut self.io {
            Io::Dev(f) => exchange(f, cmd),
            #[cfg(unix)]
            Io::Sock(s) => exchange(s, cmd),
        }
    }

    /// Sends a command; the response after its header, or the TPM's error.
    fn call(&mut self, tag: u16, cc: u32, body: &[u8]) -> Result<Vec<u8>, String> {
        let cmd = command(tag, cc, body);
        for _ in 0..20 {
            let resp = self.exchange(&cmd)?;
            let rc = u32::from_be_bytes(resp[6..10].try_into().unwrap());
            if rc == 0 {
                return Ok(resp[10..].to_vec());
            }
            if !RC_AGAIN.contains(&rc) {
                return Err(format!("TPM error 0x{rc:03x}"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err("the TPM stayed busy".into())
    }

    /// Makes the key for `salt` inside the TPM: (transient handle, SSH public blob).
    fn load(&mut self, salt: &[u8]) -> Result<(u32, Vec<u8>), String> {
        let mut body = vec![];
        put_u32(&mut body, RH_OWNER);
        pw_auth(&mut body);
        put_b(&mut body, &[0, 0, 0, 0]); // inSensitive: empty userAuth and data
        put_b(&mut body, &template(salt));
        put_b(&mut body, &[]); // outsideInfo
        put_u32(&mut body, 0); // creationPCR: none
        let resp = self.call(ST_SESSIONS, CC_CREATE_PRIMARY, &body)?;
        let mut r = R(&resp);
        let handle = r.u32()?;
        let blob = (|| {
            let _param_size = r.u32()?;
            let public = r.b()?;
            let mut p = R(public);
            let (ty, _name, _attrs) = (p.u16()?, p.u16()?, p.u32()?);
            let _policy = p.b()?;
            let (sym, scheme) = (p.u16()?, p.u16()?);
            if ty != ALG_ECC || sym != ALG_NULL || scheme != ALG_ECDSA {
                return Err("unexpected TPM key".to_string());
            }
            let (_hash, curve, _kdf) = (p.u16()?, p.u16()?, p.u16()?);
            if curve != ECC_NIST_P256 {
                return Err("unexpected TPM curve".into());
            }
            let (x, y) = (coord(p.b()?)?, coord(p.b()?)?);
            let mut point = vec![4u8];
            point.extend_from_slice(&x);
            point.extend_from_slice(&y);
            let mut b = vec![];
            w::put_string(&mut b, w::ECDSA_P256.as_bytes());
            w::put_string(&mut b, b"nistp256");
            w::put_string(&mut b, &point);
            Ok(b)
        })();
        match blob {
            Ok(b) => Ok((handle, b)),
            Err(e) => {
                self.flush(handle);
                Err(e)
            }
        }
    }

    fn flush(&mut self, handle: u32) {
        let _ = self.call(ST_NO_SESSIONS, CC_FLUSH_CONTEXT, &handle.to_be_bytes());
    }

    /// The SSH public key blob of the key for `salt`.
    pub fn public_blob(&mut self, salt: &[u8]) -> Result<Vec<u8>, String> {
        let (h, blob) = self.load(salt)?;
        self.flush(h);
        Ok(blob)
    }

    /// An SSH signature over `data` by the key for `salt`, made only if that
    /// key's public blob is `expect`.
    pub fn sign(&mut self, salt: &[u8], expect: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
        let (h, blob) = self.load(salt)?;
        let r = if blob != expect {
            Err("the TPM holds a different key (was it cleared?)".to_string())
        } else {
            self.sign_loaded(h, data)
        };
        self.flush(h);
        r
    }

    fn sign_loaded(&mut self, handle: u32, data: &[u8]) -> Result<Vec<u8>, String> {
        let digest = Sha256::digest(data);
        let mut body = vec![];
        put_u32(&mut body, handle);
        pw_auth(&mut body);
        put_b(&mut body, &digest);
        put_u16(&mut body, ALG_ECDSA);
        put_u16(&mut body, ALG_SHA256);
        put_u16(&mut body, ST_HASHCHECK);
        put_u32(&mut body, RH_NULL);
        put_b(&mut body, &[]);
        let resp = self.call(ST_SESSIONS, CC_SIGN, &body)?;
        let mut r = R(&resp);
        let _param_size = r.u32()?;
        let (alg, _hash) = (r.u16()?, r.u16()?);
        if alg != ALG_ECDSA {
            return Err("unexpected TPM signature".into());
        }
        let (sr, ss) = (r.b()?, r.b()?);
        let mut inner = vec![];
        w::put_mpint(&mut inner, sr);
        w::put_mpint(&mut inner, ss);
        let mut out = vec![];
        w::put_string(&mut out, w::ECDSA_P256.as_bytes());
        w::put_string(&mut out, &inner);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_and_command_framing() {
        let t = template(&[7u8; 32]);
        // type, nameAlg, attributes, empty policy, NULL sym, ECDSA/SHA-256, P-256, NULL kdf, x, empty y.
        assert_eq!(&t[..4], &[0x00, 0x23, 0x00, 0x0B]);
        assert_eq!(u32::from_be_bytes(t[4..8].try_into().unwrap()), 0x0004_0472);
        assert_eq!(t.len(), 2 + 2 + 4 + 2 + 2 + 4 + 2 + 2 + 34 + 2);
        let c = command(ST_NO_SESSIONS, CC_FLUSH_CONTEXT, &0x8000_0000u32.to_be_bytes());
        assert_eq!(c, [0x80, 0x01, 0, 0, 0, 14, 0, 0, 0x01, 0x65, 0x80, 0, 0, 0]);
        assert_eq!(coord(&[1, 2]).unwrap()[30..], [1, 2]);
        assert!(coord(&[0; 33]).is_err());
    }
}
