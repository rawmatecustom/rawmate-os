//! `rawmate` CLI — local agent runtime control.
//!
//! Commands: init, doctor, agents, run, runs, events, sync, workflow,
//! matching.
//! Everything works offline; `sync`/`login` engage the official network when
//! configured (Phase 2+).

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use rawmate_agent_protocol::{
    EventEnvelope, LicenseScope, Provenance, ProvenanceMethod, Visibility,
};
use rawmate_agent_sdk::{ApprovalGate, EventSink};
use rawmate_config::Config;
use rawmate_directory::{company_json, DirectoryIndex, DownloadOptions, SearchQuery};
use rawmate_events::{sync_from_config, EventSync};
use rawmate_memory::Memory;
use rawmate_runtime::{
    load_manifest_file, AgentRuntime, CliApprovalGate, DenyAllApprovals, MemoryEventSink,
};
use rawmate_tools::default_tools;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

mod agent_runner;
mod demo;
mod matching;
mod workflow;

#[derive(Parser)]
#[command(
    name = "rawmate",
    version,
    about = "RawMate local agent runtime — BYOK AI agents for commerce"
)]
struct Cli {
    /// Config file path (default: ~/.rawmate/rawmate.toml or ./rawmate.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Agent manifest or directory for `run`
    #[arg(long, global = true)]
    agent: Option<PathBuf>,
    /// Non-interactive: deny all approval requests
    #[arg(long, global = true)]
    yes: bool,
    /// Directory searched for agent manifests by id (default: agents)
    #[arg(long, global = true, default_value = "agents")]
    agents_dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a starter config in the current directory
    Init,
    /// Check config, providers, keys, and local storage
    Doctor,
    /// Show local runtime statistics (runs, events, token usage)
    Stats,
    /// Inspect the effective layered configuration
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// List discovered agent manifests
    Agents {
        #[arg(long, default_value = "agents")]
        dir: PathBuf,
    },
    /// Run an agent: `rawmate run --agent agents/buyer-discovery/agent.json "find HVAC suppliers"`
    Run {
        /// Task/message for the agent
        message: String,
        /// Conversation history file (JSON array of {role, content})
        #[arg(long)]
        history: Option<PathBuf>,
    },
    /// List recent runs
    Runs {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Only runs with this status (e.g. completed, failed, running)
        #[arg(long)]
        status: Option<String>,
    },
    /// Show one run by id
    RunShow { id: String },
    /// Tail the local event queue
    Events {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Only unsynced events
        #[arg(long)]
        pending: bool,
    },
    /// Search the local directory snapshot or look up one company
    Directory {
        /// Keyword to search for (omit when using --profile)
        #[arg(long)]
        query: Option<String>,
        /// ISO country code (e.g. US or IN)
        #[arg(long)]
        country: Option<String>,
        /// State/province code or name
        #[arg(long)]
        state: Option<String>,
        /// Category fragment
        #[arg(long)]
        category: Option<String>,
        /// Max results (1-50, default 10)
        #[arg(long, default_value_t = 10)]
        limit: u32,
        /// 0-based result offset for pagination
        #[arg(long, default_value_t = 0)]
        offset: u32,
        /// Company type filter, e.g. supplier or buyer
        #[arg(long, value_name = "COMPANY_TYPE")]
        company_type: Option<String>,
        /// Look up one company by id, slug, or domain instead of searching
        #[arg(long)]
        profile: Option<String>,
    },
    /// Download a directory snapshot to a local path (checksum + size limited)
    DirectoryDownload {
        /// HTTP(S) URL of the snapshot (.json or .json.gz)
        #[arg(long)]
        url: String,
        /// Destination path (an existing file requires approval)
        #[arg(long)]
        dest: PathBuf,
        /// Expected SHA-256 hex digest; if omitted, tries <url>.sha256 sidecar
        #[arg(long)]
        sha256: Option<String>,
        /// Do not fetch the <url>.sha256 sidecar when --sha256 is not set
        #[arg(long)]
        no_sidecar: bool,
        /// Maximum download size in bytes (default: 536870912 / 512 MiB)
        #[arg(long, default_value_t = rawmate_directory::DEFAULT_MAX_SNAPSHOT_BYTES)]
        max_bytes: u64,
    },
    /// Delete a local directory snapshot file (requires approval)
    DirectoryDelete {
        /// Snapshot file path to delete
        #[arg(long)]
        path: PathBuf,
    },
    /// Create or show the local installation identity
    Install,
    /// Run the reference ingest server (local Phase 2b stub)
    Server {
        #[arg(long, default_value_t = 8787)]
        port: u16,
    },
    /// Issue a scoped ingest token from the reference server
    Token {
        /// Comma-separated scopes (default: events:write)
        #[arg(long, value_delimiter = ',', default_value = "events:write")]
        scopes: Vec<String>,
        /// Token lifetime in seconds (optional)
        #[arg(long)]
        expires_in_secs: Option<i64>,
    },
    /// Queue a local event for sync
    Emit {
        #[arg(long)]
        event_type: String,
        #[arg(long)]
        entity_type: String,
        #[arg(long)]
        entity_id: String,
        #[arg(long)]
        payload: String,
        #[arg(long, default_value = "private")]
        visibility: String,
        #[arg(long, default_value = "private")]
        license_scope: String,
    },
    /// Push queued events to the official RawMate network (needs config)
    Sync,
    /// Validate or run durable workflows (`rawmate workflow --help`)
    Workflow {
        #[command(subcommand)]
        action: workflow::WorkflowAction,
    },
    /// Rank companies from a directory snapshot against match criteria
    Matching {
        #[command(subcommand)]
        action: matching::MatchingAction,
    },
    /// Offline mock demos (no external providers; all commercial data is mock).
    Demo {
        #[command(subcommand)]
        action: DemoAction,
    },
}

/// Offline mock demo workflows.
#[derive(Subcommand)]
enum DemoAction {
    /// Walk a buyer through a scripted mock purchase: discover suppliers from
    /// the local snapshot, shortlist, quote, award behind an approval gate,
    /// create an order, deliver it, and process one return/refund. Supplier
    /// records come from the snapshot; all commercial records are mock.
    Buy {
        /// Local .json/.json.gz directory snapshot (defaults to the configured snapshot)
        #[arg(long)]
        snapshot: Option<PathBuf>,
        /// Scripted human decision for the award gate: approve (default), deny, or prompt on stdin
        #[arg(long, value_parser = ["approve", "deny", "prompt"], default_value = "approve")]
        decision: String,
        /// Print a single JSON object instead of a human timeline
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print the effective merged config with all secret values redacted
    Show,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let cfg = load_config(cli.config.as_deref())?;

    match cli.command {
        Command::Init => cmd_init()?,
        Command::Doctor => cmd_doctor(&cfg).await?,
        Command::Stats => cmd_stats(&cfg)?,
        Command::Config { action } => match action {
            ConfigAction::Show => cmd_config_show(&cfg, cli.config.as_deref())?,
        },
        Command::Agents { dir } => cmd_agents(&dir)?,
        Command::Run { message, history } => {
            cmd_run(&cfg, cli.agent.as_deref(), &message, history, cli.yes).await?
        }
        Command::Runs { limit, status } => cmd_runs(&cfg, limit, status.as_deref())?,
        Command::RunShow { id } => cmd_run_show(&cfg, &id)?,
        Command::Events { limit, pending } => cmd_events(&cfg, limit, pending)?,
        Command::Directory {
            query,
            country,
            state,
            category,
            limit,
            offset,
            company_type,
            profile,
        } => {
            let args = DirectoryQuery {
                query,
                country,
                state,
                category,
                company_type,
                limit,
                offset,
            };
            cmd_directory(&cfg, args, profile)?
        }
        Command::DirectoryDownload {
            url,
            dest,
            sha256,
            no_sidecar,
            max_bytes,
        } => {
            cmd_directory_download(&cfg, &url, &dest, sha256, no_sidecar, max_bytes, cli.yes)
                .await?
        }
        Command::DirectoryDelete { path } => cmd_directory_delete(&path, cli.yes).await?,
        Command::Sync => cmd_sync(&cfg).await?,
        Command::Install => cmd_install(&cfg)?,
        Command::Server { port } => cmd_server(port).await?,
        Command::Token {
            scopes,
            expires_in_secs,
        } => cmd_token_issue(&cfg, &scopes, expires_in_secs).await?,
        Command::Emit {
            event_type,
            entity_type,
            entity_id,
            payload,
            visibility,
            license_scope,
        } => cmd_emit(
            &cfg,
            event_type,
            entity_type,
            entity_id,
            payload,
            visibility,
            license_scope,
        )?,
        Command::Workflow { action } => {
            workflow::run_command(
                &cfg,
                action,
                workflow::WorkflowOptions {
                    deny_all_approvals: cli.yes,
                    agents_dir: cli.agents_dir.clone(),
                },
            )
            .await?
        }
        Command::Matching { action } => matching::run_command(&cfg, action)?,
        Command::Demo { action } => match action {
            DemoAction::Buy {
                snapshot,
                decision,
                json,
            } => {
                let code = demo::run_command(
                    &cfg,
                    demo::DemoOptions {
                        snapshot,
                        decision: demo::Decision::parse(&decision),
                        json,
                    },
                )
                .await?;
                std::process::exit(code);
            }
        },
    }
    Ok(())
}

fn load_config(path: Option<&std::path::Path>) -> Result<Config> {
    if let Some(p) = path {
        let text = std::fs::read_to_string(p)
            .with_context(|| format!("cannot read config {}", p.display()))?;
        return Ok(toml::from_str(&text)?);
    }
    rawmate_config::load()
}

fn open_memory(cfg: &Config) -> Result<Arc<Memory>> {
    let path = rawmate_config::resolve_db_path(cfg);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    Ok(Arc::new(Memory::open(&path)?))
}

fn cmd_init() -> Result<()> {
    let config = r#"# RawMate local runtime config
# Keys are NEVER stored here — providers name the env var holding the key.

[model]
default_provider = "openai-compatible"
default_model = "gpt-4o-mini"

[providers.openai-compatible]
kind = "openai-compatible"
base_url = "https://api.openai.com/v1"
key_env = "OPENAI_API_KEY"

# [providers.groq]
# kind = "openai-compatible"
# base_url = "https://api.groq.com/openai/v1"
# key_env = "GROQ_API_KEY"
# default_model = "openai/gpt-oss-120b"

# [providers.anthropic]
# kind = "anthropic"
# key_env = "ANTHROPIC_API_KEY"
# default_model = "claude-sonnet-4-5"

# [providers.google]
# kind = "google"
# key_env = "GEMINI_API_KEY"
# default_model = "gemini-2.0-flash"

# [providers.mock]
# kind = "mock"
# Offline canned responses — set default_provider = "mock" to try the
# runtime with zero API keys.

# [providers.ollama]
# kind = "ollama"
# base_url = "http://localhost:11434/v1"
# (no key needed for local models)

[runtime]
max_tool_rounds = 6
run_timeout_secs = 300
db_path = "rawmate.db"

[network]
# api_base_url = "https://www.rawmatecustom.com"
# token_env = "RAWMATE_TOKEN"
"#;
    std::fs::write("rawmate.toml", config)?;
    println!("Created rawmate.toml — add your provider key env vars, then run:");
    println!("  rawmate doctor");
    println!("  rawmate run --agent agents/examples/hello-buyer/agent.json \"hello\"");
    Ok(())
}

async fn cmd_doctor(cfg: &Config) -> Result<()> {
    println!("RawMate doctor");
    println!(
        "  config: default_provider={} model={:?}",
        cfg.model.default_provider, cfg.model.default_model
    );
    println!("  db: {}", rawmate_config::resolve_db_path(cfg).display());
    let installation = open_memory(cfg)?
        .kv_get("installation_id")?
        .and_then(|v| v.as_str().map(str::to_string));
    println!(
        "  installation: {}",
        installation.unwrap_or_else(|| "not set (run `rawmate install`)".to_string())
    );

    let mut ok = true;
    for (name, p) in &cfg.providers {
        let key_status = match &p.key_env {
            Some(env) => {
                if std::env::var(env).map(|v| !v.is_empty()).unwrap_or(false) {
                    "key present".to_string()
                } else {
                    ok = false;
                    format!("MISSING env {env}")
                }
            }
            None => "keyless".to_string(),
        };
        println!(
            "  provider {name}: kind={} model={:?} {}",
            p.kind, p.default_model, key_status
        );
    }
    if cfg.providers.is_empty() {
        println!(
            "  no providers configured — run `rawmate init` or add [providers.*] to rawmate.toml"
        );
        ok = false;
    }

    let db_path = rawmate_config::resolve_db_path(cfg);
    match Memory::open(&db_path) {
        Ok(_) => println!("  storage: OK ({})", db_path.display()),
        Err(e) => {
            println!("  storage: FAIL {e}");
            ok = false;
        }
    }
    match &cfg.network.api_base_url {
        Some(base) => {
            println!("  network: configured ({})", base.trim_end_matches('/'));
            // Cheap reachability probe — never fails doctor, short timeout.
            let url = format!("{}/api/v1", base.trim_end_matches('/'));
            match reqwest::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()
            {
                Ok(client) => match client.get(&url).send().await {
                    Ok(res) => {
                        println!("  network reachability: reachable (HTTP {})", res.status())
                    }
                    Err(e) => println!("  network reachability: unreachable ({e})"),
                },
                Err(_) => println!("  network reachability: skipped (no HTTP client)"),
            }
            match &cfg.network.token_env {
                Some(name) => {
                    let set = std::env::var(name).map(|v| !v.is_empty()).unwrap_or(false);
                    println!(
                        "  network token: env {name} {}",
                        if set { "set" } else { "NOT set" }
                    );
                }
                None => println!("  network token: no token_env configured"),
            }
        }
        None => println!("  network: offline (no api_base_url)"),
    }
    match directory_snapshot_path(cfg) {
        None => {
            println!("  directory: not configured (directory_search/company_profile will error)")
        }
        Some(path) => match DirectoryIndex::load(&path) {
            Ok(index) => println!(
                "  directory: OK ({} companies, {})",
                index.len(),
                path.display()
            ),
            Err(e) => {
                println!("  directory: FAIL {e}");
                ok = false;
            }
        },
    }
    println!(
        "  http allow hosts: {}",
        if cfg.network.http_allow_hosts.is_empty() {
            "defaults only".to_string()
        } else {
            cfg.network.http_allow_hosts.join(", ")
        }
    );
    if !ok {
        anyhow::bail!("doctor found problems");
    }
    Ok(())
}

/// Effective directory snapshot path: config file, then RAWMATE_DIRECTORY_SNAPSHOT.
fn directory_snapshot_path(cfg: &Config) -> Option<PathBuf> {
    let env_path = std::env::var("RAWMATE_DIRECTORY_SNAPSHOT").ok();
    let raw = cfg
        .directory
        .snapshot_path
        .as_deref()
        .or(env_path.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(PathBuf::from(raw))
}

fn load_directory_index(cfg: &Config) -> Result<Option<Arc<DirectoryIndex>>> {
    let Some(path) = directory_snapshot_path(cfg) else {
        return Ok(None);
    };
    if !path.is_file() {
        anyhow::bail!(
            "directory snapshot not found: {} (set [directory] snapshot_path or RAWMATE_DIRECTORY_SNAPSHOT)",
            path.display()
        );
    }
    let index = DirectoryIndex::load(&path)?;
    tracing::info!(
        path = %path.display(),
        companies = index.len(),
        "loaded directory snapshot"
    );
    Ok(Some(Arc::new(index)))
}

#[derive(Debug, Default)]
struct DirectoryQuery {
    query: Option<String>,
    country: Option<String>,
    state: Option<String>,
    category: Option<String>,
    company_type: Option<String>,
    limit: u32,
    offset: u32,
}

async fn cmd_directory_download(
    _cfg: &Config,
    url: &str,
    dest: &Path,
    sha256: Option<String>,
    no_sidecar: bool,
    max_bytes: u64,
    yes_flag: bool,
) -> Result<()> {
    // Consequential action: overwriting an existing snapshot requires explicit approval.
    if dest.exists() {
        let approvals: Arc<dyn ApprovalGate> = if yes_flag {
            Arc::new(DenyAllApprovals)
        } else {
            Arc::new(CliApprovalGate)
        };
        let action = "directory.snapshot.overwrite";
        let detail = format!(
            "Download snapshot from {url} and overwrite existing file {} (max_bytes={max_bytes}).",
            dest.display()
        );
        let approved = approvals.request(action, &detail).await;
        if !approved {
            anyhow::bail!(
                "approval denied for {action}; snapshot was not downloaded or overwritten"
            );
        }
    }

    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create snapshot directory {}", parent.display()))?;
        }
    }

    let opts = DownloadOptions {
        max_bytes,
        sha256,
        fetch_sidecar_checksum: !no_sidecar,
        timeout: Duration::from_secs(120),
    };
    let out = DirectoryIndex::download_snapshot(url, dest, &opts)
        .await
        .with_context(|| format!("download directory snapshot from {url}"))?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "path": out.path,
            "bytes": out.bytes,
            "sha256": out.sha256,
            "checksum_verified": out.checksum_verified,
            "max_bytes": max_bytes,
        }))?
    );
    Ok(())
}

async fn cmd_directory_delete(path: &Path, yes_flag: bool) -> Result<()> {
    if !path.exists() {
        anyhow::bail!("directory snapshot not found: {}", path.display());
    }
    let approvals: Arc<dyn ApprovalGate> = if yes_flag {
        Arc::new(DenyAllApprovals)
    } else {
        Arc::new(CliApprovalGate)
    };
    let action = "directory.snapshot.delete";
    let detail = format!("Delete local directory snapshot {}", path.display());
    let approved = approvals.request(action, &detail).await;
    if !approved {
        anyhow::bail!("approval denied for {action}; snapshot was not deleted");
    }
    std::fs::remove_file(path)
        .with_context(|| format!("delete directory snapshot {}", path.display()))?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "deleted": path,
        }))?
    );
    Ok(())
}

fn cmd_directory(cfg: &Config, query: DirectoryQuery, profile: Option<String>) -> Result<()> {
    let index = load_directory_index(cfg)?.ok_or_else(|| {
        anyhow::anyhow!(
            "directory snapshot not configured; set [directory] snapshot_path or RAWMATE_DIRECTORY_SNAPSHOT"
        )
    })?;

    if let Some(key) = profile {
        match index.get(&key) {
            Some(company) => println!(
                "{}",
                serde_json::to_string_pretty(&company_json(company, None))?
            ),
            None => println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "found": false,
                    "key": key,
                    "message": "No company with that id, slug, or domain in the configured snapshot."
                }))?
            ),
        }
        return Ok(());
    }

    let args = query;
    let text = args
        .query
        .ok_or_else(|| anyhow::anyhow!("--query is required unless --profile is used"))?;
    let limit = args.limit.clamp(1, 50) as usize;
    let results = index.search_scored(&SearchQuery {
        text,
        country: args.country,
        state: args.state,
        category: args.category,
        company_type: args.company_type,
        limit,
        offset: args.offset as usize,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "count": results.len(),
            "limit": limit,
            "offset": args.offset,
            "results": results
                .iter()
                .map(|(score, c)| company_json(c, Some(*score)))
                .collect::<Vec<_>>()
        }))?
    );
    Ok(())
}

fn cmd_agents(dir: &Path) -> Result<()> {
    let manifests = rawmate_runtime::load_manifest_dir(dir)?;
    if manifests.is_empty() {
        println!("No agent manifests found in {}", dir.display());
        return Ok(());
    }
    for (m, path) in manifests {
        println!("{}  {}  ({})", m.id, m.name, path.display());
        println!(
            "    side={} version={} tools={}",
            m.side,
            m.version,
            m.tools.join(",")
        );
    }
    Ok(())
}

async fn cmd_run(
    cfg: &Config,
    agent_path: Option<&Path>,
    message: &str,
    history_path: Option<PathBuf>,
    yes_flag: bool,
) -> Result<()> {
    let path = agent_path
        .map(Path::to_path_buf)
        .or_else(|| std::env::args().nth(2).map(PathBuf::from))
        .context("no agent manifest — pass --agent <path/to/agent.json>")?;

    let (manifest, prompt_opt) = load_manifest_file(&path)?;
    let system_prompt = prompt_opt
        .or(manifest.system_prompt.clone())
        .unwrap_or_else(|| format!("You are {}. {}", manifest.name, manifest.description));

    let memory = open_memory(cfg)?;
    let events: Arc<dyn EventSink> = Arc::new(MemoryEventSink::new(memory.clone()));
    let approvals: Arc<dyn ApprovalGate> = if yes_flag {
        Arc::new(DenyAllApprovals)
    } else {
        Arc::new(CliApprovalGate)
    };

    let directory = load_directory_index(cfg)?;
    let installation_id = ensure_installation(cfg)?;
    let tools = default_tools(
        Some(installation_id),
        directory,
        cfg.network.http_allow_hosts.clone(),
    );
    let runtime = AgentRuntime::new(memory, cfg.clone(), tools, events, approvals);

    let mut history = Vec::new();
    if let Some(hp) = history_path {
        let text = std::fs::read_to_string(&hp)?;
        let raw: Vec<serde_json::Value> = serde_json::from_str(&text)?;
        for h in raw {
            let role = h["role"].as_str().unwrap_or("user");
            let content = h["content"].as_str().unwrap_or("").to_string();
            history.push(match role {
                "assistant" => rawmate_models::ChatMessage::assistant(content),
                _ => rawmate_models::ChatMessage::user(content),
            });
        }
    }

    let input = json!({ "message": message });
    let out = runtime
        .run_prompt(manifest, system_prompt, input, history)
        .await?;
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

fn cmd_runs(cfg: &Config, limit: usize, status: Option<&str>) -> Result<()> {
    let memory = open_memory(cfg)?;
    // list_runs has no server-side status filter; when filtering, scan a
    // wider recent window and apply the filter client-side.
    let fetch = if status.is_some() {
        limit.max(500)
    } else {
        limit
    };
    let runs = memory.list_runs(fetch)?;
    let mut shown = 0usize;
    for r in runs {
        if let Some(s) = status {
            if r.status != s {
                continue;
            }
        }
        let preview: String = r
            .input
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .chars()
            .take(60)
            .collect();
        println!(
            "{}  {:<10} {:<10} {}  {}",
            r.id, r.status, r.agent_id, r.created_at, preview
        );
        shown += 1;
        if shown >= limit {
            break;
        }
    }
    if shown == 0 {
        match status {
            Some(s) => println!("No runs with status '{s}'."),
            None => println!("No runs recorded yet."),
        }
    }
    Ok(())
}

fn cmd_stats(cfg: &Config) -> Result<()> {
    let memory = open_memory(cfg)?;
    // Local DB is expected to be small; aggregate in-process since the
    // memory API exposes no SQL-level stats queries.
    let runs = memory.list_runs(usize::MAX)?;
    let pending = memory.unsynced_events(usize::MAX)?;

    if runs.is_empty() && pending.is_empty() {
        println!("No local data yet — run an agent or `rawmate emit` to create records.");
        println!("  db: {}", rawmate_config::resolve_db_path(cfg).display());
        return Ok(());
    }

    let mut by_status: BTreeMap<&str, usize> = BTreeMap::new();
    let mut tokens_in = 0u64;
    let mut tokens_out = 0u64;
    let mut with_tokens = 0usize;
    for r in &runs {
        *by_status.entry(r.status.as_str()).or_insert(0) += 1;
        if let (Some(ti), Some(to)) = (r.tokens_in, r.tokens_out) {
            tokens_in += ti;
            tokens_out += to;
            with_tokens += 1;
        }
    }

    println!("RawMate stats");
    println!("  db: {}", rawmate_config::resolve_db_path(cfg).display());
    println!("  runs: {} total", runs.len());
    for (status, n) in &by_status {
        println!("    {status}: {n}");
    }
    if with_tokens > 0 {
        println!("  tokens: in={tokens_in} out={tokens_out} (across {with_tokens} runs)");
    } else {
        println!("  tokens: none recorded");
    }
    println!("  events pending sync: {}", pending.len());
    if let Some(oldest) = pending.first() {
        let age = chrono::Utc::now() - oldest.created_at;
        println!(
            "  oldest pending event: {} ({})",
            oldest.created_at,
            fmt_duration(age)
        );
    }
    Ok(())
}

/// Compact human-readable duration, e.g. "3d 4h", "12m", "45s".
fn fmt_duration(d: chrono::Duration) -> String {
    let secs = d.num_seconds().max(0);
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m")
    } else {
        format!("{secs}s")
    }
}

fn cmd_config_show(cfg: &Config, explicit_path: Option<&Path>) -> Result<()> {
    // Determine which file (if any) supplied the config, mirroring
    // rawmate_config::load()'s first-existing-candidate behaviour.
    let source = if let Some(p) = explicit_path {
        Some(p.display().to_string())
    } else {
        rawmate_config::config_candidates()
            .into_iter()
            .find(|p| p.is_file())
            .map(|p| p.display().to_string())
    };
    match &source {
        Some(s) => println!("# source: {s}"),
        None => println!("# source: no config file (defaults + RAWMATE_* env overlay)"),
    }

    let mut out = String::new();
    out.push_str(&format!(
        "model.default_provider = {:?}\n",
        cfg.model.default_provider
    ));
    if let Some(m) = &cfg.model.default_model {
        out.push_str(&format!("model.default_model = {m:?}\n"));
    }
    out.push_str(&format!("model.temperature = {}\n", cfg.model.temperature));
    out.push_str(&format!("model.max_tokens = {}\n", cfg.model.max_tokens));

    out.push_str(&format!(
        "runtime.max_tool_rounds = {}\n",
        cfg.runtime.max_tool_rounds
    ));
    out.push_str(&format!(
        "runtime.run_timeout_secs = {}\n",
        cfg.runtime.run_timeout_secs
    ));
    out.push_str(&format!("runtime.db_path = {:?}\n", cfg.runtime.db_path));
    out.push_str(&format!(
        "directory.snapshot_path = {:?}\n",
        cfg.directory.snapshot_path
    ));

    if let Some(u) = &cfg.network.api_base_url {
        out.push_str(&format!("network.api_base_url = {u:?}\n"));
    }
    if let Some(e) = &cfg.network.token_env {
        out.push_str(&format!("network.token_env = {e:?}\n"));
    }
    if let Some(e) = &cfg.network.admin_token_env {
        out.push_str(&format!("network.admin_token_env = {e:?}\n"));
    }
    if let Some(u) = &cfg.network.snapshot_url {
        out.push_str(&format!("network.snapshot_url = {u:?}\n"));
    }
    if !cfg.network.http_allow_hosts.is_empty() {
        out.push_str(&format!(
            "network.http_allow_hosts = {:?}\n",
            cfg.network.http_allow_hosts
        ));
    }

    let mut provider_names: Vec<_> = cfg.providers.keys().collect();
    provider_names.sort();
    for &name in &provider_names {
        let p = &cfg.providers[name];
        out.push_str(&format!("providers.{name}.kind = {:?}\n", p.kind));
        if let Some(u) = &p.base_url {
            out.push_str(&format!("providers.{name}.base_url = {u:?}\n"));
        }
        // key_env is a variable NAME, never the secret value.
        if let Some(e) = &p.key_env {
            out.push_str(&format!("providers.{name}.key_env = {e:?}\n"));
        }
        if let Some(m) = &p.default_model {
            out.push_str(&format!("providers.{name}.default_model = {m:?}\n"));
        }
        out.push_str(&format!(
            "providers.{name}.timeout_secs = {}\n",
            p.timeout_secs
        ));
        out.push_str(&format!("providers.{name}.retries = {}\n", p.retries));
    }
    if provider_names.is_empty() {
        out.push_str("# no [providers.*] configured\n");
    }

    // Defensive: run the merged output through the shared redactor so any
    // secret-shaped value that slipped in is masked before printing.
    print!("{}", rawmate_config::redact_secrets(&out));
    Ok(())
}

fn cmd_run_show(cfg: &Config, id: &str) -> Result<()> {
    let memory = open_memory(cfg)?;
    let run = memory.get_run(id)?.context("run not found")?;
    println!("{}", serde_json::to_string_pretty(&run_to_json(&run))?);
    Ok(())
}

fn run_to_json(r: &rawmate_memory::RunRecord) -> serde_json::Value {
    json!({
        "id": r.id, "agent_id": r.agent_id, "status": r.status,
        "input": r.input, "output": r.output, "error": r.error,
        "steps": r.steps, "tokens_in": r.tokens_in, "tokens_out": r.tokens_out,
        "model": r.model, "provider": r.provider,
        "created_at": r.created_at, "started_at": r.started_at, "finished_at": r.finished_at,
    })
}

fn cmd_events(cfg: &Config, limit: usize, pending: bool) -> Result<()> {
    let memory = open_memory(cfg)?;
    let events = memory.unsynced_events(if pending { usize::MAX } else { limit })?;
    let shown: Vec<_> = if pending {
        events
    } else {
        events.into_iter().take(limit).collect()
    };
    for e in shown {
        println!(
            "{}  {:<28} {:<12} {} ({})",
            e.created_at, e.event_type, e.entity_id, e.agent_id, e.visibility
        );
    }
    Ok(())
}

fn cmd_install(cfg: &Config) -> Result<()> {
    let id = ensure_installation(cfg)?;
    println!("installation: {id}");
    println!(
        "sync: {}",
        if sync_from_config(cfg).is_online() {
            "online"
        } else {
            "offline (events stay local)"
        }
    );
    Ok(())
}

fn ensure_installation(cfg: &Config) -> Result<String> {
    let memory = open_memory(cfg)?;
    if let Some(Value::String(id)) = memory.kv_get("installation_id")? {
        return Ok(id);
    }
    let id = Uuid::new_v4().to_string();
    memory.kv_set("installation_id", &json!(id))?;
    Ok(id)
}

async fn cmd_server(port: u16) -> Result<()> {
    let admin = std::env::var("RAWMATE_ADMIN_TOKEN").unwrap_or_else(|_| Uuid::new_v4().to_string());
    println!("admin token: {admin}");
    println!("(generated; set RAWMATE_ADMIN_TOKEN to control it)");
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("bind 127.0.0.1:{port}"))?;
    println!("ingest server: http://127.0.0.1:{port}");
    rawmate_network::serve(listener, rawmate_network::state(admin)).await
}

async fn cmd_token_issue(
    cfg: &Config,
    scopes: &[String],
    expires_in_secs: Option<i64>,
) -> Result<()> {
    let base = cfg
        .network
        .api_base_url
        .as_deref()
        .context("set [network] api_base_url in rawmate.toml")?;
    let admin_env = cfg
        .network
        .admin_token_env
        .as_deref()
        .unwrap_or("RAWMATE_ADMIN_TOKEN");
    let admin = std::env::var(admin_env).with_context(|| format!("set {admin_env}"))?;
    let installation = ensure_installation(cfg)?;
    let url = format!(
        "{}/api/v1/installations/{}/tokens",
        base.trim_end_matches('/'),
        installation
    );
    let res = reqwest::Client::new()
        .post(&url)
        .bearer_auth(admin)
        .json(&json!({
            "scopes": scopes,
            "expires_in_secs": expires_in_secs,
        }))
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    if !res.status().is_success() {
        let body = res.text().await.unwrap_or_default();
        anyhow::bail!("token issuance failed: {body}");
    }
    let body: Value = res.json().await.context("parse token response")?;
    let token = body["token"]
        .as_str()
        .context("server did not return a token")?;
    println!("token: {token}");
    println!("scopes: {}", scopes.join(","));
    println!(
        "store this in the env var named by [network] token_env (usually RAWMATE_TOKEN) or your secret store."
    );
    Ok(())
}

/// Redact secret-shaped strings from serialized event fields before they are
/// persisted. Shared by every CLI write path so callers can't bypass redaction.
fn redact_event_json(payload_json: &str, provenance_json: &str) -> (String, String) {
    (
        rawmate_config::redact_secrets(payload_json),
        rawmate_config::redact_secrets(provenance_json),
    )
}

fn cmd_emit(
    cfg: &Config,
    event_type: String,
    entity_type: String,
    entity_id: String,
    payload: String,
    visibility: String,
    license_scope: String,
) -> Result<()> {
    let memory = open_memory(cfg)?;
    let installation = ensure_installation(cfg)?;
    let payload: Value = serde_json::from_str(&payload).context("payload must be JSON")?;

    let visibility = match visibility.as_str() {
        "private" => Visibility::Private,
        "shared" => Visibility::Shared,
        "public" => Visibility::Public,
        other => anyhow::bail!("bad visibility '{other}'"),
    };
    let license_scope = match license_scope.as_str() {
        "private" => LicenseScope::Private,
        "attributed" => LicenseScope::Attributed,
        "public" => LicenseScope::Public,
        other => anyhow::bail!("bad license_scope '{other}'"),
    };

    let mut event = EventEnvelope::new(
        "cli",
        None,
        event_type,
        entity_type,
        entity_id,
        payload,
        Provenance {
            source: "cli".into(),
            method: ProvenanceMethod::UserInput,
            evidence_refs: vec![],
            confidence: None,
            inferred: false,
        },
        visibility,
    );
    event.installation_id = Some(installation.clone());
    event.license_scope = license_scope;
    event
        .validate()
        .map_err(|e| anyhow::anyhow!("invalid event: {e}"))?;

    let payload_json = serde_json::to_string(&event.payload)?;
    let provenance_json = serde_json::to_string(&event.provenance)?;
    // Defense in depth: redact before the persistence layer sees them (memory
    // redacts again, but the CLI must not rely on that alone).
    let (payload_json, provenance_json) = redact_event_json(&payload_json, &provenance_json);
    if memory.insert_event(&event, &payload_json, &provenance_json)? {
        println!("queued: {} (installation {installation})", event.event_id);
    } else {
        println!("already queued locally: {}", event.event_id);
    }
    Ok(())
}

async fn cmd_sync(cfg: &Config) -> Result<()> {
    let memory = open_memory(cfg)?;
    let events: Arc<dyn EventSink> = Arc::new(MemoryEventSink::new(memory.clone()));
    let approvals: Arc<dyn ApprovalGate> = Arc::new(DenyAllApprovals);
    let runtime = AgentRuntime::new(memory, cfg.clone(), vec![], events, approvals);
    let sync: Arc<dyn EventSync> = sync_from_config(cfg);
    if !sync.is_online() {
        println!("Offline mode — no api_base_url/token configured. Events stay local.");
        return Ok(());
    }
    let installation_id = ensure_installation(cfg)?;
    let n = runtime.sync_events(&sync, Some(&installation_id)).await?;
    println!("Synced {n} events.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "sk-abc123def456ghi789";

    #[test]
    fn redact_event_json_masks_payload_and_provenance() {
        let payload = format!(r#"{{"api_key": "{SECRET}", "note": "hello"}}"#);
        let prov = format!(r#"{{"source": "cli", "evidence_refs": ["{SECRET}"]}}"#);

        let (payload_out, prov_out) = redact_event_json(&payload, &prov);

        assert!(!payload_out.contains(SECRET), "{payload_out}");
        assert!(!prov_out.contains(SECRET), "{prov_out}");
        assert!(payload_out.contains("[REDACTED]"), "{payload_out}");
        assert!(prov_out.contains("[REDACTED]"), "{prov_out}");
        assert!(payload_out.contains("hello"), "{payload_out}");
    }

    #[test]
    fn cmd_emit_stores_redacted_event() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rawmate-cli-emit-test-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("rawmate.db");
        let cfg = Config {
            runtime: rawmate_config::RuntimeConfig {
                db_path: db.to_string_lossy().into(),
                ..Default::default()
            },
            ..Default::default()
        };

        let secret = "sk-abc123def456ghi789";
        let payload = format!(r#"{{"api_key": "{secret}", "note": "hello"}}"#);
        cmd_emit(
            &cfg,
            "company.discovered".into(),
            "company".into(),
            "cli-redact.example".into(),
            payload,
            "private".into(),
            "private".into(),
        )
        .unwrap();

        let memory = Memory::open(&db).unwrap();
        let stored = memory.unsynced_events(10).unwrap();
        assert_eq!(stored.len(), 1);
        let stored_payload = stored[0].payload.to_string();
        assert!(
            !stored_payload.contains(secret),
            "secret leaked into stored event: {stored_payload}"
        );
        assert!(stored_payload.contains("[REDACTED]"), "{stored_payload}");
        assert!(stored_payload.contains("hello"), "{stored_payload}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn directory_delete_denies_when_yes_flag_set() {
        let dir = std::env::temp_dir().join(format!(
            "rawmate-cli-del-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("snapshot.json");
        std::fs::write(&path, "{}").unwrap();

        let err = cmd_directory_delete(&path, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("approval denied"), "{err}");
        assert!(err.contains("directory.snapshot.delete"), "{err}");
        assert!(path.exists(), "denied delete must not remove file");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn directory_download_denies_overwrite_when_yes_flag_set() {
        let dir = std::env::temp_dir().join(format!(
            "rawmate-cli-dl-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("snapshot.json");
        std::fs::write(&dest, "original").unwrap();

        let err = cmd_directory_download(
            &Config::default(),
            "http://127.0.0.1:9/nope.json",
            &dest,
            None,
            true,
            1024,
            true,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("approval denied"), "{err}");
        assert!(err.contains("directory.snapshot.overwrite"), "{err}");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "original");

        std::fs::remove_dir_all(&dir).ok();
    }
}
