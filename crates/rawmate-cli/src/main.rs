//! `rawmate` CLI — local agent runtime control.
//!
//! Commands: init, doctor, agents, run, runs, events, sync.
//! Everything works offline; `sync`/`login` engage the official network when
//! configured (Phase 2+).

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use rawmate_agent_protocol::{
    EventEnvelope, LicenseScope, Provenance, ProvenanceMethod, Visibility,
};
use rawmate_agent_sdk::{ApprovalGate, EventSink};
use rawmate_config::Config;
use rawmate_directory::{company_json, DirectoryIndex, SearchQuery};
use rawmate_events::{sync_from_config, EventSync};
use rawmate_memory::Memory;
use rawmate_runtime::{
    load_manifest_file, AgentRuntime, CliApprovalGate, DenyAllApprovals, MemoryEventSink,
};
use rawmate_tools::default_tools;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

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
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a starter config + example agent in the current directory
    Init,
    /// Check config, providers, keys, and local storage
    Doctor,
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
        Command::Agents { dir } => cmd_agents(&dir)?,
        Command::Run { message, history } => {
            cmd_run(&cfg, cli.agent.as_deref(), &message, history, cli.yes).await?
        }
        Command::Runs { limit } => cmd_runs(&cfg, limit)?,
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
    println!("  rawmate run --agent examples/hello-buyer/agent.json \"hello\"");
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
    println!(
        "  network: {}",
        if cfg.network.api_base_url.is_some() {
            "configured"
        } else {
            "offline (no api_base_url)"
        }
    );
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

fn cmd_runs(cfg: &Config, limit: usize) -> Result<()> {
    let memory = open_memory(cfg)?;
    let runs = memory.list_runs(limit)?;
    for r in runs {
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
    }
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
