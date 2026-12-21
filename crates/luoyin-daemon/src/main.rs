use std::process::ExitCode;

use clap::Parser;
use luoyin_daemon::{DaemonCli, DaemonCommand, run_serve};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = DaemonCli::parse();
    init_tracing();

    match cli.command {
        DaemonCommand::Serve(args) => {
            let cfg = match args.into_daemon_config() {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("配置错误: {err}");
                    return ExitCode::from(2);
                }
            };
            if let Err(err) = run_serve(cfg).await {
                eprintln!("{err}");
                return ExitCode::from(1);
            }
            ExitCode::SUCCESS
        }
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("luoyin_daemon=info,luoyin_runtime=info,warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}
