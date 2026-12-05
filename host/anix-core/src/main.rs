use std::process::ExitCode as StdExitCode;

use anix_core::cli;

anix_os::install_legacy_win9x_allocator!();

fn main() -> StdExitCode {
    anix_os::init_legacy_win9x();
    cli::run().into()
}
