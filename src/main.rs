//! `nbox` multicall binary entrypoint.
//!
//! Dispatches to the read-only shim hot path when `argv[0]` is `node`, `npm`, or `npx`, before
//! initializing `clap`.

use std::env;
use std::ffi::OsString;
use std::process::ExitCode;

use nbox::store::ShimTool;
use nbox::{cli, shim};

fn main() -> ExitCode {
    let mut args = env::args_os();
    if let Some(argv0) = args.next()
        && let Some(tool) = ShimTool::from_argv0(&argv0)
    {
        let remaining: Vec<OsString> = args.collect();
        return shim::run(tool, &remaining);
    }
    cli::run()
}
