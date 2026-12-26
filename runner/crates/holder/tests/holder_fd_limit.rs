//! A holder keeps a few descriptors per pane. Started under the usual soft
//! limit of 1024 it ran out at about 330 panes and every new pane failed with
//! "dup of fd 1021 failed". Its own test binary: the limit is per process.
#![cfg(unix)]

use std::time::{Duration, Instant};
use tmuxedo_holder::server::{self, Config};

fn nofile() -> libc::rlimit {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes the struct it is given.
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) }, 0);
    l
}

#[test]
fn a_running_holder_raises_its_soft_descriptor_limit() {
    let low = libc::rlimit {
        rlim_cur: 256,
        ..nofile()
    };
    // SAFETY: lowering the soft limit of this test process.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low) }, 0);

    let dir = tempfile::tempdir().unwrap();
    let bound = server::bind(&Config {
        socket: dir.path().join("h.sock"),
        ring_capacity: 1024,
    })
    .unwrap();
    std::thread::spawn(move || server::run(bound));

    let end = Instant::now() + Duration::from_secs(5);
    while nofile().rlim_cur <= 256 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(nofile().rlim_cur > 1024, "soft limit is still {}", nofile().rlim_cur);
}
