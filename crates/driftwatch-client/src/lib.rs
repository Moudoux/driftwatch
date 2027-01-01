//! Submits jobs to Driftwatch and serves their files. See docs/JOBS.md.
//!
//! So far this is the file server only: nothing submits a job yet.

#[cfg(not(target_os = "linux"))]
compile_error!("driftwatch-client needs Linux: it stays inside a folder with openat2");

mod files;

pub use files::Files;

/// The file server without a control stream, for tests that bring their own streams. Not part of the library's interface.
#[doc(hidden)]
pub mod serve {
    pub use crate::files::{FileServer, OpenFiles, Worker};
}
