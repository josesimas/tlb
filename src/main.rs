use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};

use tlb::auth::Tokens;
use tlb::compiler::HttpTud;
use tlb::explore::Explore;
use tlb::policy::Policy;
use tlb::registry::Registry;
use tlb::server::{self, App};
use tlb::store::SqliteStore;
use tlb::verify::SavedTest;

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
        /// Compile a contract for a request that has none, by asking TUD. Without this a
        /// request with no contract is a 404 and no model is ever involved.
        #[arg(long)]
        explore: bool,
        /// Where `tud serve` answers, for --explore.
        #[arg(long, default_value = "http://127.0.0.1:7883")]
        tud: String,
        /// The token `tud serve` was started with.
        #[arg(long, env = "TUD_TOKEN", hide_env_values = true)]
        tud_token: Option<String>,
        /// The secret that callers' tokens are signed with (JWT, HS256). A caller sends
        /// `Authorization: Bearer <token>`; `sub` is who they are and `role` their role.
        #[arg(long, env = "TLB_TOKEN_SECRET", hide_env_values = true)]
        token_secret: Option<String>,
    },
    /// Run the saved test of every contract, keeping nothing: each still answers the request
    /// it was made for, and a caller who owns nothing still can't reach what others own.
    Test {
        #[command(flatten)]
        place: Place,
    },
    /// Print a signed token for trying things out, as a sign-in service would issue one.
    Token {
        /// Who the token says the caller is.
        #[arg(long)]
        sub: String,
        #[arg(long)]
        role: Option<String>,
        /// How many seconds it is good for.
        #[arg(long, default_value_t = 3600)]
        ttl: i64,
        #[arg(long, env = "TLB_TOKEN_SECRET", hide_env_values = true)]
        token_secret: String,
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
    fn tlb(&self) -> PathBuf {
        self.dir.join("tlb")
    }

    fn contracts(&self) -> PathBuf {
        self.tlb().join("contracts")
    }

    fn policy(&self) -> Result<Policy> {
        Policy::load(&self.tlb().join("policy.toml"))
    }

    fn open(&self) -> Result<(Registry, SqliteStore)> {
        let db = match &self.db {
            Some(db) => db.clone(),
            None => only_database(&self.dir)?,
        };
        let store = SqliteStore::open(&db).map_err(|e| anyhow!("{e}"))?;
        let registry = Registry::load(&self.contracts(), &store)?;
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
        Cmd::Test { place } => {
            let (registry, store) = place.open()?;
            let policy = place.policy()?;
            let dir = place.tlb().join("tests");
            let mut files: Vec<PathBuf> = match std::fs::read_dir(&dir) {
                Ok(entries) => entries.filter_map(|e| e.ok().map(|e| e.path())).collect(),
                Err(_) => Vec::new(),
            };
            files.retain(|p| p.to_string_lossy().ends_with(".test.yaml"));
            files.sort();
            let mut failed = 0;
            for file in &files {
                let test: SavedTest = serde_yaml_ng::from_str(&std::fs::read_to_string(file)?)
                    .with_context(|| format!("{} isn't a test", file.display()))?;
                match test.run(&registry, &store, &policy) {
                    Ok(()) => eprintln!("tlb:   ok    {}", test.contract),
                    Err(why) => {
                        failed += 1;
                        eprintln!("tlb:   FAIL  {}: {why}", test.contract);
                    }
                }
            }
            let untested = registry
                .endpoints()
                .iter()
                .filter(|e| !dir.join(format!("{}.test.yaml", e.contract.id)).exists())
                .count();
            eprintln!(
                "tlb: {} of {} test(s) passed; {untested} contract(s) have no test",
                files.len() - failed,
                files.len()
            );
            if failed > 0 {
                bail!("{failed} test(s) failed");
            }
            Ok(())
        }
        Cmd::Token {
            sub,
            role,
            ttl,
            token_secret,
        } => {
            let tokens = Tokens::new(&token_secret).map_err(|e| anyhow!("{e}"))?;
            let mut claims = serde_json::json!({ "sub": sub, "exp": tlb::auth::now() + ttl });
            if let Some(role) = role {
                claims["role"] = role.into();
            }
            println!("{}", tokens.sign(&claims));
            Ok(())
        }
        Cmd::Serve {
            place,
            host,
            port,
            dev_auth,
            explore,
            tud,
            tud_token,
            token_secret,
        } => {
            let policy = place.policy()?;
            let tokens = token_secret
                .map(|secret| Tokens::new(&secret).map_err(|e| anyhow!("{e}")))
                .transpose()?;
            if explore {
                // The first contract of a new application has no folder to go into yet.
                std::fs::create_dir_all(place.contracts())?;
            }
            let (registry, store) = place.open()?;
            let explore = if explore {
                let token = tud_token
                    .ok_or_else(|| anyhow!("--explore needs TUD's token (--tud-token or TUD_TOKEN)"))?;
                let compiler = HttpTud::new(&tud, &token);
                let status = compiler.status().map_err(|e| anyhow!("{e}"))?;
                eprintln!(
                    "tlb: exploring: a request with no contract is compiled by TUD at {tud} (database {})",
                    status["database"]["name"].as_str().unwrap_or("?")
                );
                Some(Explore::new(Box::new(compiler), place.tlb()))
            } else {
                None
            };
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
            if tokens.is_none() && !dev_auth {
                eprintln!(
                    "tlb: nobody can sign in: set TLB_TOKEN_SECRET to accept signed tokens"
                );
            }
            let mut app = App::new(registry, store, dev_auth, explore);
            app.policy = policy;
            app.tokens = tokens;
            let app = Arc::new(app);
            axum::serve(listener, server::router(app))
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
            Ok(())
        }
    }
}
