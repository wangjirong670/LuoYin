use std::process::ExitCode;

use clap::Parser;
use luoyin_cli::{Cli, run_cli};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    run_cli(cli).await
}
