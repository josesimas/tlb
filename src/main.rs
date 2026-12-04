use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};

use tlb::registry::Registry;
use tlb::server::{self, App};
use tlb::store::SqliteStore;

/// TLB, the living backend: serves the contracts in an application's folder from its TUD
/// database.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve the contracts over HTTP.
    Serve {
        #[command(flatten)]
        place: Place,
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 7884)]
        port: u16,
        /// Trust the TLB-Dev-User header as the caller. Only for a machine nobody else can
        /// reach: anyone who can connect can be anyone.
        #[arg(long)]
        dev_auth: bool,
    },
    /// Check the contracts against the database and list them.
    Check {
        #[command(flatten)]
        place: Place,
    },
}

#[derive(Args)]
struct Place {
    /// The application's folder: contracts in tlb/contracts, the database beside it.
    #[arg(long, default_value = ".")]
    dir: PathBuf,
    /// The SQLite file, if it isn't the only .sqlite file in the folder.
    #[arg(long)]
    db: Option<PathBuf>,
}

impl Place {
    fn open(&self) -> Result<(Registry, SqliteStore)> {
        let db = match &self.db {
            Some(db) => db.clone(),
            None => only_database(&self.dir)?,
        };
        let store = SqliteStore::open(&db).map_err(|e| anyhow!("{e}"))?;
        let registry = Registry::load(&self.dir.join("tlb").join("contracts"), &store)?;
        Ok((registry, store))
    }
}

fn only_database(dir: &Path) -> Result<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("no folder at {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "sqlite"))
        .collect();
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => bail!("no .sqlite file in {} (--db names one)", dir.display()),
        _ => bail!("several .sqlite files in {}; --db picks one", dir.display()),
    }
}

/// One line per contract, and how many no longer fit the layout of their tables.
fn report(registry: &Registry) -> usize {
    let mut moved = 0;
    for e in registry.endpoints() {
        let c = &e.contract;
        let note = match e.schema_current {
            Some(false) => {
                moved += 1;
                "  (its tables changed shape since it was written)"
            }
            _ if !c.state.served() => "  (not served)",
            _ => "",
        };
        eprintln!(
            "tlb:   {:<7} {:<28} {}{note}",
            c.route.method,
            c.route.path,
            c.label()
        );
    }
    moved
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Check { place } => {
            let (registry, store) = place.open()?;
            eprintln!(
                "tlb: {} contract(s) hold up against {}",
                registry.endpoints().len(),
                store.path().display()
            );
            if report(&registry) > 0 {
                bail!("some contracts were written for a different layout");
            }
            Ok(())
        }
        Cmd::Serve {
            place,
            host,
            port,
            dev_auth,
        } => {
            let (registry, store) = place.open()?;
            let listener = tokio::net::TcpListener::bind((host.as_str(), port))
                .await
                .with_context(|| format!("can't listen on {host}:{port}"))?;
            eprintln!(
                "tlb: serving {} contract(s) from {} at http://{}",
                registry.endpoints().len(),
                store.path().display(),
                listener.local_addr()?
            );
            report(&registry);
            if dev_auth {
                eprintln!(
                    "tlb: warning: --dev-auth trusts the TLB-Dev-User header; anyone who can \
                     connect can be anyone"
                );
            }
            let app = Arc::new(App {
                registry,
                store,
                dev_auth,
            });
            axum::serve(listener, server::router(app))
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
            Ok(())
        }
    }
}
