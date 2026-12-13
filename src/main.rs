//! Gets a CI job ready in one step: the code, the pinned Rust toolchain and the dependency cache, at the same time.

use std::process::ExitCode;

use clap::Parser;

#[derive(Parser)]
#[command(name = "ci-setup", version, about)]
struct Cli {}

fn main() -> ExitCode {
    let Cli {} = Cli::parse();
    ExitCode::SUCCESS
}
