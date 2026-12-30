#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::disallowed_methods, clippy::disallowed_types)
)]

pub mod daemon;
pub mod inspector;
pub mod scrollback;
pub mod state;
pub mod vt;

pub use daemon::run_daemon;
