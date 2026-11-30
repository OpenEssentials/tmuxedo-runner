//! The runner's platform layer (docs/design/windows.md §2, slice W0). Code
//! elsewhere names what it needs from the OS through here; `unix` is
//! today's behaviour moved unchanged, `windows` is what exists so far plus
//! stubs that return [`unsupported`] (never a panic). The holder's layer
//! (`tmuxedo_holder::platform`) holds what both binaries share: paths,
//! pipe names, DACLs, the holder transport.
//!
//! The `fs` module re-exports the std Unix extension traits on Unix and
//! gives Windows traits with the same method names, so a caller swaps one
//! `use` line instead of growing `cfg` blocks.

pub use tmuxedo_holder::platform::{paths, pipe, sig, unsupported};

pub mod console;
pub mod exe;
pub mod link;
pub mod tree;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;
