use std::process::ExitCode;

use anyhow::Result;
use benchmark_harness::run::{run, RunArgs};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "bench", about = "Pathfinder benchmark harness")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Measure one or more binaries and save the raw results.
    Run {
        #[command(flatten)]
        args: RunArgs,
    },
}

fn main() -> ExitCode {
    match run_command() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

/// Run the chosen subcommand.
fn run_command() -> Result<()> {
    match Cli::parse().command {
        Cmd::Run { args } => {
            let run_dir = run(&args)?;
            // Only the path goes to stdout, so scripts can capture it.
            println!("Results written to: {}", run_dir.display());
        }
    }
    Ok(())
}
