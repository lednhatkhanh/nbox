//! Shared helpers for integration tests.

use std::io::ErrorKind;
use std::process::{Command, Output};
use std::thread;
use std::time::Duration;

const MAX_ETXTBSY_RETRIES: usize = 20;
const RETRY_DELAY: Duration = Duration::from_millis(5);

/// Runs `cmd.output()`, retrying briefly on Linux `ETXTBSY` (`ExecutableFileBusy`).
///
/// Parallel test threads can race when one thread forks while another holds a freshly written
/// executable file descriptor open before `execve` closes `O_CLOEXEC` descriptors.
#[expect(
    unreachable_pub,
    reason = "shared test helper included in integration test crates via `mod common`"
)]
pub fn run_output(cmd: &mut Command) -> Output {
    for attempt in 0..MAX_ETXTBSY_RETRIES {
        match cmd.output() {
            Ok(output) => return output,
            Err(err)
                if err.kind() == ErrorKind::ExecutableFileBusy
                    && attempt + 1 < MAX_ETXTBSY_RETRIES =>
            {
                thread::sleep(RETRY_DELAY);
            }
            Err(err) => panic!("failed to execute {cmd:?}: {err}"),
        }
    }
    unreachable!("loop returns or panics within MAX_ETXTBSY_RETRIES")
}
