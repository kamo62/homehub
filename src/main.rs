mod addon;
mod collector;
mod deye_cloud;
mod supervisor;
mod telemetry;
mod web;

use std::io::{self, BufRead, Read};
use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    version,
    about = "Local solar telemetry and Home Assistant add-on conversion"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the dashboard and read-only API on loopback.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8080")]
        bind: SocketAddr,
        /// Age in seconds before the last reading is shown as stale.
        #[arg(long, default_value_t = telemetry::MAX_GAP, value_parser = clap::value_parser!(i64).range(5..=7200))]
        stale_after: i64,
        #[arg(long, conflicts_with = "demo", required_unless_present = "demo")]
        db: Option<PathBuf>,
        /// Run with isolated, synthetic telemetry in memory.
        #[arg(long)]
        demo: bool,
    },
    /// Collect read-only telemetry using a locally supplied register profile.
    Collect {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, required_unless_present = "once")]
        db: Option<PathBuf>,
        /// Print one decoded sample and exit without changing the database.
        #[arg(long, conflicts_with = "db")]
        once: bool,
    },
    /// List DeyeCloud stations or collect read-only station snapshots.
    DeyeCloud {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, required_unless_present_any = ["once", "list_stations"])]
        db: Option<PathBuf>,
        #[arg(long, conflicts_with_all = ["db", "list_stations"])]
        once: bool,
        #[arg(long, conflicts_with = "db")]
        list_stations: bool,
    },
    /// Ingest versioned JSON lines from an external adapter.
    Ingest {
        #[arg(long)]
        db: PathBuf,
    },
    /// Inspect, convert or run an explicitly chosen add-on replacement.
    Addon {
        #[command(subcommand)]
        action: addon::Action,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Serve {
            bind,
            db,
            demo,
            stale_after,
        } => web::serve(bind, db, demo, stale_after).await,
        Command::Collect { config, db, once } => collector::run(&config, db.as_deref(), once),
        Command::DeyeCloud {
            config,
            db,
            once,
            list_stations,
        } => deye_cloud::run(&config, db.as_deref(), once, list_stations).await,
        Command::Ingest { db } => {
            let mut store = telemetry::Store::open(&db)?;
            let mut input = io::stdin().lock();
            for number in 1.. {
                let mut line = Vec::new();
                let bytes = (&mut input).take(8193).read_until(b'\n', &mut line)?;
                if bytes == 0 {
                    break;
                }
                ensure!(
                    line.len() <= 8192,
                    "line {number}: maximum size is 8192 bytes"
                );
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let sample = serde_json::from_slice(&line)
                    .with_context(|| format!("invalid telemetry at line {number}"))?;
                store
                    .put(&sample)
                    .with_context(|| format!("line {number}"))?;
            }
            Ok(())
        }
        Command::Addon { action } => addon::run(action).await,
    }
}
