//! `$TMUXEDO_SECRETS_DIR/NAME`: a dropped key as a FIFO (docs/design/secret-drop.md
//! §9.3), for tools that take a path and cannot be wrapped by `secret exec`.
//!
//! - A named pipe, mode 0600, in a 0700 folder per target
//!   (`<state>/drops/<paneId>`). It holds nothing at rest: a writer thread
//!   opens it for writing, which waits for a reader; each reader that opens it
//!   is one use (asked of the daemon, which counts it and ends a `once` drop),
//!   gets the value once, then EOF.
//! - At expiry, last use, revoke or replacement the daemon ends the drop and
//!   [`Fifo`] is dropped: the path is unlinked and a waiting writer let go.
//! - A FIFO cannot tell who reads it (no peer pid): only drops given with the
//!   file mode and **without** a program allowlist get one (§9.4).
//!
//! Unix only; Windows keeps exec (a named pipe per drop is its later form).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use zeroize::Zeroizing;

/// The writer thread asks the daemon whether an open is a use (`true`: write
/// the value); the daemon counts it (`Daemon::on_fifo_use`).
pub struct FifoUse {
    pub id: String,
    pub reply: std::sync::mpsc::Sender<bool>,
}

/// The folder a target's FIFOs live in: `<state>/drops/<target id>`, the id
/// with anything but `[A-Za-z0-9._-]` as `_` (a pane id `w1:p2` is `w1_p2`).
pub fn dir_for(state_dir: &Path, target_id: &str) -> PathBuf {
    let safe: String = target_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = if safe.is_empty() || safe.chars().all(|c| c == '.') {
        "_".to_string()
    } else {
        safe
    };
    state_dir.join("drops").join(safe)
}

/// Remove what a previous runner left (its FIFOs died with it).
pub fn clear(state_dir: &Path) {
    let _ = std::fs::remove_dir_all(state_dir.join("drops"));
}

/// A live FIFO. Dropping it unlinks the path and lets a waiting writer go.
pub struct Fifo {
    path: PathBuf,
    shared: Arc<Mutex<Shared>>,
}

/// What the writer and [`Fifo`]'s drop share: whether it is over, and which
/// FIFO (dev, inode) is at the path now (a fresh one after every reader).
struct Shared {
    stop: bool,
    ino: (u64, u64),
}

fn private_dir(d: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(d) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let m = std::fs::symlink_metadata(d)?;
    if !m.is_dir() {
        return Err(std::io::Error::other(format!("{} is not a folder", d.display())));
    }
    std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))
}

fn ino_of(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(p).ok().map(|m| (m.dev(), m.ino()))
}

/// A new FIFO (0600) at a name beside `path`, to be renamed over it.
fn fresh(path: &Path) -> std::io::Result<PathBuf> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("x");
    let tmp = path.with_file_name(format!(".{name}.{}.{n}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let c = std::ffi::CString::new(tmp.as_os_str().as_encoded_bytes())
        .map_err(|_| std::io::Error::other("a NUL in the path"))?;
    // SAFETY: mkfifo with a valid C string.
    if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // The umask may have taken bits away, never added: still set it exactly.
    if let Err(e) = crate::platform::set_mode(&tmp, 0o600) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(tmp)
}

/// Put a fresh FIFO at `path` (atomically: a reader never finds no file),
/// unless the drop is over. Returns false when it is.
fn replace(path: &Path, shared: &Mutex<Shared>) -> std::io::Result<bool> {
    let tmp = fresh(path)?;
    let mut sh = shared.lock().unwrap_or_else(|e| e.into_inner());
    if sh.stop {
        let _ = std::fs::remove_file(&tmp);
        return Ok(false);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    sh.ino = ino_of(path).ok_or_else(|| std::io::Error::other("the FIFO went away"))?;
    Ok(true)
}

impl Fifo {
    /// Make `<dir>/<name>` and start its writer. `uses` reaches the daemon.
    pub fn start(
        dir: &Path,
        name: &str,
        id: &str,
        value: Zeroizing<Vec<u8>>,
        uses: tokio::sync::mpsc::UnboundedSender<FifoUse>,
    ) -> std::io::Result<Fifo> {
        if let Some(parent) = dir.parent() {
            private_dir(parent)?;
        }
        private_dir(dir)?;
        let path = dir.join(name);
        let shared = Arc::new(Mutex::new(Shared {
            stop: false,
            ino: (0, 0),
        }));
        replace(&path, &shared)?;
        let (p, sh, id) = (path.clone(), shared.clone(), id.to_string());
        std::thread::Builder::new()
            .name("secret-drop-fifo".into())
            .spawn(move || writer(&p, &sh, &id, &value, &uses))?;
        Ok(Fifo { path, shared })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Wait for a reader, ask whether it may have the value, write it, close
/// (EOF for the reader), and again, until stopped or refused. After each
/// reader a fresh FIFO takes the path: a reader still holding the old one
/// sees EOF (no writer is left on it), never a second copy, and a use is
/// never counted for a reader that only lingered.
fn writer(
    path: &Path,
    shared: &Mutex<Shared>,
    id: &str,
    value: &[u8],
    uses: &tokio::sync::mpsc::UnboundedSender<FifoUse>,
) {
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    loop {
        // Blocks until a reader opens it (or Fifo::drop opens it to let go).
        let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(path) else {
            return;
        };
        {
            let sh = shared.lock().unwrap_or_else(|e| e.into_inner());
            // Only ever the FIFO this thread made (not a file put in its place).
            let ok = f.metadata().is_ok_and(|m| (m.dev(), m.ino()) == sh.ino);
            if sh.stop || !ok {
                return;
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        if uses
            .send(FifoUse {
                id: id.to_string(),
                reply: tx,
            })
            .is_err()
        {
            return;
        }
        let served = rx.recv_timeout(std::time::Duration::from_secs(10)) == Ok(true);
        if served {
            // A reader that left already gets EPIPE here (SIGPIPE is ignored); the use stays counted.
            let _ = f.write_all(value);
        }
        if !served || !matches!(replace(path, shared), Ok(true)) {
            return;
        }
        drop(f);
    }
}

impl Drop for Fifo {
    fn drop(&mut self) {
        let mut sh = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        sh.stop = true;
        if ino_of(&self.path) != Some(sh.ino) {
            return;
        }
        // A non-blocking reader open never waits, and lets a writer blocked
        // in open() go; it then sees `stop` and closes without writing.
        let unblock = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&self.path);
        let _ = std::fs::remove_file(&self.path);
        drop(sh);
        drop(unblock);
        if let Some(d) = self.path.parent() {
            // Gone when it was the last one; a non-empty folder stays.
            let _ = std::fs::remove_dir(d);
        }
    }
}

use std::os::unix::fs::OpenOptionsExt;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    #[test]
    fn dirs_are_one_per_target_and_safe() {
        let s = Path::new("/st");
        assert_eq!(dir_for(s, "w1:p2"), Path::new("/st/drops/w1_p2"));
        assert_eq!(dir_for(s, "../x"), Path::new("/st/drops/.._x"));
        assert_eq!(dir_for(s, ".."), Path::new("/st/drops/_"));
        assert_eq!(dir_for(s, ""), Path::new("/st/drops/_"));
    }

    // proof:secret-drop/use
    #[test]
    fn each_open_is_one_use_and_the_fifo_goes_when_dropped() {
        let st = tempfile::tempdir().unwrap();
        let dir = dir_for(st.path(), "w1:p1");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let f = Fifo::start(&dir, "API_KEY", "d_aaaaaaaaaa", Zeroizing::new(b"v-0123".to_vec()), tx).unwrap();
        let m = std::fs::symlink_metadata(f.path()).unwrap();
        assert!(m.file_type().is_fifo());
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        // The daemon's side: yes twice, then no.
        let answers = std::thread::spawn(move || {
            let mut n = 0;
            while let Some(u) = rx.blocking_recv() {
                assert_eq!(u.id, "d_aaaaaaaaaa");
                n += 1;
                let _ = u.reply.send(n <= 2);
            }
            n
        });
        let read = |p: &Path| {
            let mut s = String::new();
            std::fs::File::open(p).unwrap().read_to_string(&mut s).unwrap();
            s
        };
        assert_eq!(read(f.path()), "v-0123");
        assert_eq!(read(f.path()), "v-0123", "until_expiry: each open is a use");
        assert_eq!(read(f.path()), "", "refused: EOF, nothing");
        let path = f.path().to_path_buf();
        drop(f);
        assert!(!path.exists(), "unlinked");
        assert!(!dir.exists(), "the empty folder goes too");
        drop(answers);
    }

    #[test]
    fn dropping_lets_a_waiting_writer_go_without_a_use() {
        let st = tempfile::tempdir().unwrap();
        let dir = dir_for(st.path(), "w1:p1");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let f = Fifo::start(&dir, "K", "d_bbbbbbbbbb", Zeroizing::new(b"v-0123".to_vec()), tx).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(f);
        // The writer thread ends (its sender with it) without asking for a use.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match rx.try_recv() {
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
                Ok(_) => panic!("no reader, no use"),
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                Err(_) => panic!("the writer is still waiting"),
            }
        }
    }
}
