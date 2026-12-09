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
use tlb::usage::Usage;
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
        /// Don't note each call in tlb/usage.jsonl.
        #[arg(long)]
        no_usage: bool,
    },
    /// Say which contracts are called, how often and how fast, from tlb/usage.jsonl.
    Usage {
        #[command(flatten)]
        place: Place,
    },
    /// Write the contracts as an OpenAPI document: to tlb/openapi.yaml, or to a file given.
    Openapi {
        #[command(flatten)]
        place: Place,
        /// Where to write it; `-` prints it.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Send a file of sample requests (.http) to a running TLB, so that its endpoints are
    /// compiled before anyone waits for them.
    Warm {
        /// Requests separated by `###`: a line like `POST /todos`, headers, a blank line, a body.
        file: PathBuf,
        /// Where the TLB to warm answers.
        #[arg(long, default_value = "http://127.0.0.1:7884")]
        url: String,
        /// A header to send with every request, such as `TLB-Dev-User: 7`.
        #[arg(short = 'H', long = "header")]
        headers: Vec<String>,
    },
    /// Write the contracts out as an ordinary Axum project that needs neither TLB nor TUD:
    /// one handler per contract and the schema as a migration.
    Eject {
        /// The folder to write the project to. It must be empty or not exist.
        out: PathBuf,
        #[command(flatten)]
        place: Place,
        /// The name of the new crate (default: the folder's name).
        #[arg(long)]
        name: Option<String>,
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
        Cmd::Usage { place } => {
            let (registry, _) = place.open()?;
            let file = place.tlb().join("usage.jsonl");
            let all = tlb::usage::summarize(&file)
                .with_context(|| format!("can't read {}", file.display()))?;
            let now = tlb::auth::now();
            println!(
                "{:<28} {:>7} {:>8} {:>8} {:>9} {:>9}  last called",
                "contract", "calls", "refused", "failed", "mean ms", "max ms"
            );
            for (name, s) in all.iter().filter(|(name, _)| !name.is_empty()) {
                let ago = match now - s.last_at {
                    d if d < 120 => format!("{d}s ago"),
                    d if d < 7200 => format!("{}m ago", d / 60),
                    d if d < 172_800 => format!("{}h ago", d / 3600),
                    d => format!("{}d ago", d / 86_400),
                };
                let gone = if registry.has(name) { "" } else { "  (no such contract now)" };
                let (mean, max) = match s.mean_ms {
                    Some(mean) => (format!("{mean:.2}"), format!("{:.2}", s.max_ms)),
                    None => ("-".into(), "-".into()),
                };
                println!(
                    "{name:<28} {:>7} {:>8} {:>8} {mean:>9} {max:>9}  {ago}{gone}",
                    s.calls, s.refusals, s.failures
                );
            }
            let unused: Vec<&str> = registry
                .endpoints()
                .iter()
                .map(|e| e.contract.id.as_str())
                .filter(|id| !all.contains_key(*id))
                .collect();
            if !unused.is_empty() {
                println!("never called: {}", unused.join(", "));
            }
            if let Some(s) = all.get("") {
                println!("{} call(s) reached no contract", s.calls);
            }
            Ok(())
        }
        Cmd::Openapi { place, output } => {
            let (registry, store) = place.open()?;
            let text = serde_yaml_ng::to_string(&tlb::openapi::document(&registry, &store))?;
            let file = output.unwrap_or_else(|| place.tlb().join("openapi.yaml"));
            if file.as_os_str() == "-" {
                print!("{text}");
            } else {
                std::fs::write(&file, text)
                    .with_context(|| format!("can't write {}", file.display()))?;
                eprintln!(
                    "tlb: described {} contract(s) in {}",
                    registry.endpoints().len(),
                    file.display()
                );
            }
            Ok(())
        }
        Cmd::Warm { file, url, headers } => {
            let text = std::fs::read_to_string(&file)
                .with_context(|| format!("can't read {}", file.display()))?;
            let samples = tlb::warm::parse(&text)
                .map_err(|e| anyhow!("{}: {e}", file.display()))?;
            let extra = headers
                .iter()
                .map(|h| {
                    h.split_once(':')
                        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
                        .ok_or_else(|| anyhow!("{h:?} isn't a header like `Name: value`"))
                })
                .collect::<Result<Vec<_>>>()?;
            let (mut compiled, mut failed) = (0, 0);
            // Sending waits on the network, and for a compilation on a model.
            tokio::task::spawn_blocking({
                let (url, samples) = (url.clone(), samples.clone());
                move || {
                    let mut counts = (0, 0);
                    tlb::warm::send(&url, &samples, &extra, |sample, outcome| {
                        let what = format!("{} {}", sample.method, sample.target);
                        match outcome {
                            Ok(o) => {
                                if o.compiled {
                                    counts.0 += 1;
                                }
                                if o.status >= 400 {
                                    counts.1 += 1;
                                }
                                eprintln!(
                                    "tlb:   {} {what:<36} {:<24} {:>7.0} ms{}{}",
                                    o.status,
                                    o.contract.as_deref().unwrap_or("-"),
                                    o.took.as_secs_f64() * 1000.0,
                                    if o.compiled { "  compiled" } else { "" },
                                    o.message.as_ref().map(|m| format!("  {m}")).unwrap_or_default()
                                );
                            }
                            Err(e) => {
                                counts.1 += 1;
                                eprintln!("tlb:   --- {what}: {e}");
                            }
                        }
                    });
                    counts
                }
            })
            .await
            .map(|counts| (compiled, failed) = counts)?;
            eprintln!(
                "tlb: sent {} request(s) to {url}: {compiled} compiled, {failed} not answered",
                samples.len()
            );
            if failed > 0 {
                bail!("{failed} request(s) weren't answered");
            }
            Ok(())
        }
        Cmd::Eject { out, place, name } => {
            let (registry, store) = place.open()?;
            let policy = place.policy()?;
            let name = name
                .or_else(|| out.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "backend".into())
                .to_ascii_lowercase()
                .replace(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_', "-");
            let schema = store.schema_sql().map_err(|e| anyhow!("{e}"))?;
            let ejected = tlb::eject::eject(&out, &name, &registry, &policy, &schema)?;
            eprintln!(
                "tlb: wrote {} handler(s) and {} schema statement(s) to {}",
                ejected.handlers,
                schema.len(),
                out.display()
            );
            for note in &ejected.notes {
                eprintln!("tlb:   to finish by hand: {note}");
            }
            eprintln!("tlb: try it with `cargo run` in that folder (see its README.md)");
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
                let name = file
                    .file_name()
                    .map(|n| n.to_string_lossy().trim_end_matches(".test.yaml").to_string())
                    .unwrap_or_default();
                match test.run(&registry, &store, &policy) {
                    Ok(()) => eprintln!("tlb:   ok    {name}"),
                    Err(why) => {
                        failed += 1;
                        eprintln!("tlb:   FAIL  {name}: {why}");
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
            no_usage,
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
            if !no_usage {
                let file = place.tlb().join("usage.jsonl");
                match Usage::open(&file) {
                    Ok(usage) => app.usage = Some(usage),
                    Err(e) => eprintln!("tlb: calls aren't noted: can't write {}: {e}", file.display()),
                }
            }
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
