//! `nbox` library crate.
//!
//! Only modern macOS (27+) and Linux are supported; Windows is rejected at compile time.

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("nbox only supports modern macOS (27+) and Linux; Windows is not supported");

pub mod cli;
pub mod diag;
pub mod install;
pub mod log;
pub mod resolve;
pub mod shim;
pub mod store;
