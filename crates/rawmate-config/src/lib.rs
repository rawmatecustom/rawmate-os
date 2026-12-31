//! Layered configuration for the RawMate local runtime.
//!
//! Precedence (lowest → highest): built-in defaults < `rawmate.toml` <
//! `RAWMATE_*` environment variables < per-invocation flags (handled by the CLI).
//!
//! Secrets are NEVER stored in config files. A provider entry names the env var
//! holding the key (`key_env`); values are resolved at call time and never
//! logged or serialized.

use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub model: ModelConfig,
    #[serde(default)]
    pub providers: HashMap<String, ProviderConfig>,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    #[serde(default)]
    pub directory: DirectoryConfig,
    #[serde(default)]
    pub network: NetworkConfig,
    /// Upstream data-provider settings. The TOML section is
    /// `[data_provider]`; the legacy `[treg]` section name still parses via
    /// the serde alias so existing configs keep working.
    #[serde(default, alias = "treg")]
    pub data_provider: TregConfig,
    #[serde(default)]
    pub outreach: OutreachConfig,
    #[serde(default)]
    pub mailbox: MailboxConfig,
    #[serde(default)]
    pub os_sync: OsSyncConfig,
    #[serde(default)]
    pub mcp: McpConfig,
}

/// Local directory data. Kept separate from the official network so offline
/// runs can use a snapshot without any API credentials.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DirectoryConfig {
    /// Path to a `.json` or `.json.gz` directory export used by
    /// `directory_search` / `company_profile`. If unset, those tools fail with
    /// a clear "not configured" error rather than returning empty results.
    #[serde(default)]
    pub snapshot_path: Option<String>,
    /// Base URL of the RawMate directory API (e.g.
    /// `https://app.rawmate.com`). When set together with `token_env`, the
    /// directory tools call `GET {api_base_url}/api/v1/companies[...]`
    /// instead of the local snapshot. The local snapshot remains the default
    /// when this is unset — everything still works fully offline.
    #[serde(default)]
    pub api_base_url: Option<String>,
    /// Name of the environment variable holding the directory API token
    /// (`rmt_...`). The value is resolved at call time and is NEVER stored in
    /// config, logged, or serialized — same convention as `key_env`.
    #[serde(default)]
    pub token_env: Option<String>,
}

/// How the data-provider client reaches the upstream provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TregMode {
    /// Call the provider directly with a member/agent-scoped token.
    /// This is the default — agents pay against the user's own provider
    /// account.
    #[default]
    Direct,
    /// Call the RawMate server proxy (`/api/v1/treg/*`) with an `rmt_` token
    /// (`data:read`/`data:call` scopes). Spend is billed against the user's
    /// RawMate dashboard balance; the local daily cap still applies as
    /// defense-in-depth.
    Rawmate,
}

/// Data-provider settings (see `rawmate-treg`). All fields optional —
/// resolution to concrete defaults happens in
/// `rawmate_treg::TregSettings::from_config`. Token *values* are never stored
/// here; only env var names.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TregConfig {
    /// `direct` (default) calls the provider directly; `rawmate` calls the
    /// RawMate server proxy so spend hits the dashboard balance instead of a
    /// provider account.
    #[serde(default)]
    pub mode: TregMode,
    /// RawMate server base URL for `mode = "rawmate"` (e.g.
    /// `https://www.rawmatecustom.com`). Falls back to `[network]
    /// api_base_url` when unset. Ignored in direct mode.
    #[serde(default)]
    pub api_base_url: Option<String>,
    /// Env var holding the member/agent-scoped provider token (direct mode)
    /// or the `rmt_` token (rawmate mode). Default `RAWMATE_DATA_TOKEN`.
    #[serde(default)]
    pub token_env: Option<String>,
    /// Env var holding an org-admin token for balance endpoints. Falls back
    /// to `token_env` when unset.
    #[serde(default)]
    pub admin_token_env: Option<String>,
    /// Org id for `GET /orgs/{org_id}/balance`.
    #[serde(default)]
    pub org_id: Option<String>,
    /// API base URL. Default is the provider's public endpoint.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Per-customer daily spend cap USD (local ledger). Default `2.0`; `0` disables.
    #[serde(default)]
    pub daily_cap_usd: Option<f64>,
    /// Per-enrichment-job provider spend ceiling USD. Default `0.50`.
    #[serde(default)]
    pub job_ceiling_usd: Option<f64>,
    /// Minimum readable provider balance USD for paid jobs. Default `1.0`.
    #[serde(default)]
    pub min_balance_usd: Option<f64>,
    /// Default HTTP timeout seconds. Default `30`.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// Outbound-channel settings (currently email only). All fields optional —
/// `OutreachEmailSettings::from_config` resolves to `None` unless every
/// required field is present, so a partial section means "channel off".
/// Credentials are NEVER stored here; `user_env`/`pass_env` name the env vars
/// holding them (same convention as `key_env`/`token_env`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OutreachConfig {
    #[serde(default)]
    pub email: OutreachEmailConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct OutreachEmailConfig {
    /// SMTP server hostname, e.g. `smtp.example.com`.
    #[serde(default)]
    pub host: Option<String>,
    /// SMTP port. Defaults per `security`: 587 starttls, 465 tls, 25 plain.
    #[serde(default)]
    pub port: Option<u16>,
    /// Env var NAME holding the SMTP username.
    #[serde(default)]
    pub user_env: Option<String>,
    /// Env var NAME holding the SMTP password.
    #[serde(default)]
    pub pass_env: Option<String>,
    /// `From:` address, e.g. `agent@rawmate.local`.
    #[serde(default)]
    pub from_addr: Option<String>,
    /// `starttls` (default) | `tls` (implicit TLS/SMTPS) | `plain`.
    #[serde(default)]
    pub security: Option<String>,
}

/// SMTP transport security mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EmailSecurity {
    /// STARTTLS upgrade on the submission port (default, port 587).
    #[default]
    StartTls,
    /// Implicit TLS (SMTPS, port 465).
    Tls,
    /// Unencrypted SMTP (port 25) — local/dev relays only.
    Plain,
}

/// Resolved email settings — contains env var NAMES, never secret values.
#[derive(Debug, Clone)]
pub struct OutreachEmailSettings {
    pub host: String,
    pub port: u16,
    pub user_env: String,
    pub pass_env: String,
    pub from_addr: String,
    pub security: EmailSecurity,
}

impl OutreachEmailSettings {
    /// Resolve `[outreach.email]` from config. Returns `None` unless host,
    /// user_env, pass_env, and from_addr are all non-empty. Unknown
    /// `security` values fall back to the secure `starttls` default; `plain`
    /// must be requested explicitly.
    pub fn from_config(cfg: &Config) -> Option<Self> {
        let e = &cfg.outreach.email;
        let host = e.host.as_deref()?.trim();
        let user_env = e.user_env.as_deref()?.trim();
        let pass_env = e.pass_env.as_deref()?.trim();
        let from_addr = e.from_addr.as_deref()?.trim();
        if host.is_empty() || user_env.is_empty() || pass_env.is_empty() || from_addr.is_empty() {
            return None;
        }
        let security = match e
            .security
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .as_deref()
        {
            Some("tls") | Some("smtps") => EmailSecurity::Tls,
            Some("plain") | Some("none") => EmailSecurity::Plain,
            _ => EmailSecurity::StartTls,
        };
        let port = e.port.unwrap_or(match security {
            EmailSecurity::StartTls => 587,
            EmailSecurity::Tls => 465,
            EmailSecurity::Plain => 25,
        });
        Some(Self {
            host: host.to_string(),
            port,
            user_env: user_env.to_string(),
            pass_env: pass_env.to_string(),
            from_addr: from_addr.to_string(),
            security,
        })
    }
}

/// Inbound mailbox settings ([mailbox]) for the `mail_check` tool. All
/// fields optional — `MailboxSettings::from_config` resolves to `None` unless
/// host, user_env, and pass_env are all non-empty, so a partial section means
/// "channel off". Credentials are NEVER stored here; `user_env`/`pass_env`
/// name the env vars holding them (same convention as `key_env`/`token_env`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MailboxConfig {
    /// IMAP server hostname, e.g. `imap.gmail.com`.
    #[serde(default)]
    pub imap_host: Option<String>,
    /// IMAP port. Default 993 (implicit TLS) or 143 for `starttls`.
    #[serde(default)]
    pub imap_port: Option<u16>,
    /// Env var NAME holding the IMAP username.
    #[serde(default)]
    pub user_env: Option<String>,
    /// Env var NAME holding the IMAP password or app password.
    #[serde(default)]
    pub pass_env: Option<String>,
    /// Mailbox to select and poll. Default `INBOX`.
    #[serde(default)]
    pub mailbox: Option<String>,
    /// `implicit_tls` (default) | `starttls`.
    #[serde(default)]
    pub tls: Option<String>,
}

/// Resolved IMAP settings — contains env var NAMES, never secret values.
#[derive(Debug, Clone)]
pub struct MailboxSettings {
    pub imap_host: String,
    pub imap_port: u16,
    pub user_env: String,
    pub pass_env: String,
    pub mailbox: String,
    /// true = implicit TLS (port 993 style), false = STARTTLS upgrade.
    pub implicit_tls: bool,
}

impl MailboxSettings {
    /// Resolve `[mailbox]` from config. Returns `None` unless imap_host,
    /// user_env, and pass_env are all non-empty; unknown `tls` values fall
    /// back to the secure implicit-TLS default.
    pub fn from_config(cfg: &Config) -> Option<Self> {
        let m = &cfg.mailbox;
        let host = m.imap_host.as_deref()?.trim();
        let user_env = m.user_env.as_deref()?.trim();
        let pass_env = m.pass_env.as_deref()?.trim();
        if host.is_empty() || user_env.is_empty() || pass_env.is_empty() {
            return None;
        }
        let implicit_tls = !matches!(
            m.tls.as_deref().map(|s| s.trim().to_lowercase()).as_deref(),
            Some("starttls")
        );
        let port = m.imap_port.unwrap_or(if implicit_tls { 993 } else { 143 });
        let mailbox = m
            .mailbox
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("INBOX");
        Some(Self {
            imap_host: host.to_string(),
            imap_port: port,
            user_env: user_env.to_string(),
            pass_env: pass_env.to_string(),
            mailbox: mailbox.to_string(),
            implicit_tls,
        })
    }
}

/// Optional "os sync" cloud mirror (Cloudflare Worker + D1). When `api_url`
/// is set, `rawmate sync` additionally pushes pending events, recent runs,
/// and a whitelist of KV keys to the worker. Local SQLite remains the source
/// of truth — the mirror is best-effort and never required for offline work.
/// The token VALUE is never stored here; `token_env` names the env var.
#[derive(Debug, Clone, Deserialize)]
pub struct OsSyncConfig {
    /// Worker base URL, e.g. `https://os-sync.<subdomain>.workers.dev`.
    /// Empty/absent = os sync mirror disabled.
    #[serde(default)]
    pub api_url: Option<String>,
    /// Env var NAME holding the bearer token for `/v1/*` routes.
    /// Defaults to `RAWMATE_OS_SYNC_TOKEN`.
    #[serde(default = "default_os_sync_token_env")]
    pub token_env: String,
    /// Max events per `POST /v1/events` batch. The worker caps at 500;
    /// the default stays well under it.
    #[serde(default = "default_os_sync_batch_size")]
    pub batch_size: usize,
}

fn default_os_sync_token_env() -> String {
    "RAWMATE_OS_SYNC_TOKEN".into()
}

fn default_os_sync_batch_size() -> usize {
    200
}

impl Default for OsSyncConfig {
    /// Mirrors the serde field defaults so `Config::default()` (no TOML)
    /// behaves identically to a parsed `[os_sync]` section.
    fn default() -> Self {
        Self {
            api_url: None,
            token_env: default_os_sync_token_env(),
            batch_size: default_os_sync_batch_size(),
        }
    }
}

/// Effective token env var name — falls back to the default when the config
/// value is blank (e.g. `token_env = ""`).
pub fn os_sync_token_env(cfg: &OsSyncConfig) -> &str {
    let t = cfg.token_env.trim();
    if t.is_empty() {
        "RAWMATE_OS_SYNC_TOKEN"
    } else {
        t
    }
}

impl OsSyncConfig {
    /// `(base_url, token_env_name)` when os sync is configured, else `None`.
    /// Does NOT resolve the token value — call [`os_sync_token_env`] +
    /// [`resolve_env_nonempty`] at push time.
    pub fn endpoint(&self) -> Option<(String, String)> {
        let url = self.api_url.as_deref()?.trim();
        if url.is_empty() {
            return None;
        }
        Some((
            url.trim_end_matches('/').to_string(),
            os_sync_token_env(self).to_string(),
        ))
    }

    /// Resolve the bearer token from the environment at call time.
    /// Returns `None` when the env var is unset or empty; the value is never
    /// logged or stored.
    pub fn token(&self) -> Option<String> {
        resolve_env_nonempty(os_sync_token_env(self))
    }
}

/// MCP server settings for `rawmate mcp` (stdio transport). All fields
/// optional; there are no secrets here — `[mcp]` only tunes the approval
/// policy applied to tool calls that would otherwise prompt a human.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpConfig {
    /// How the MCP approval gate decides for side-effecting tool calls
    /// (there is no terminal prompt on the stdio transport):
    ///
    /// - `never` (default): every approval-gated action is denied. Gated tools
    ///   return a clear error telling the caller to use `rawmate run`/`ui` or
    ///   change this setting.
    /// - `paid`: only spend/send actions are auto-approved — approval actions
    ///   prefixed `data.` or `outreach.` (paid provider calls and outbound
    ///   email). Everything else is denied.
    /// - `all`: every approval request is granted. Only for fully trusted
    ///   local hosts; the host app can then spend money and send email.
    #[serde(default)]
    pub auto_approve: McpAutoApprove,
}

/// Approval policy for the MCP stdio server. See [`McpConfig::auto_approve`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpAutoApprove {
    #[default]
    Never,
    Paid,
    All,
}

/// Resolved directory-API settings (base URL + env var *name*). Constructed
/// via [`DirectoryConfig::api`]; contains no secret material.
#[derive(Debug, Clone)]
pub struct DirectoryApiConfig {
    pub base_url: String,
    pub token_env: String,
}

impl DirectoryApiConfig {
    /// Resolve the bearer token from the environment at call time.
    /// Returns `None` when the env var is unset or empty. The value is never
    /// logged or stored.
    pub fn token(&self) -> Option<String> {
        resolve_env_nonempty(&self.token_env)
    }
}

impl DirectoryConfig {
    /// The directory API settings, or `None` when either half is missing.
    /// Both `api_base_url` and `token_env` must be present for API mode;
    /// a partial config is treated as unconfigured (offline snapshot mode).
    pub fn api(&self) -> Option<DirectoryApiConfig> {
        let base_url = self.api_base_url.as_deref()?.trim();
        let token_env = self.token_env.as_deref()?.trim();
        if base_url.is_empty() || token_env.is_empty() {
            return None;
        }
        Some(DirectoryApiConfig {
            base_url: base_url.trim_end_matches('/').to_string(),
            token_env: token_env.to_string(),
        })
    }
}

/// Read a non-empty env var by name. Shared by provider keys and the
/// directory API token; values are never logged.
pub fn resolve_env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// First non-empty env var among `names` (in order). Used for the
/// `RAWMATE_DATA_*` → `RAWMATE_TREG_*` fallback chain.
fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|n| resolve_env_nonempty(n))
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelConfig {
    /// Provider name (key into `providers`) used when an agent does not
    /// specify its own model.
    #[serde(default = "default_provider")]
    pub default_provider: String,
    /// Model id passed to the provider (e.g. "gpt-4o-mini", "claude-sonnet-4-5").
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default = "default_temperature")]
    pub temperature: f32,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            default_provider: default_provider(),
            default_model: None,
            temperature: default_temperature(),
            max_tokens: default_max_tokens(),
        }
    }
}

fn default_provider() -> String {
    "openai-compatible".into()
}
fn default_temperature() -> f32 {
    0.3
}
fn default_max_tokens() -> u32 {
    4096
}

/// One model provider. `kind` selects the adapter:
/// `openai-compatible` | `anthropic` | `google` | `ollama` (openai-compatible
/// preset with a local default base_url) | `mock` (offline canned responses,
/// no key or network required).
#[derive(Debug, Clone, Deserialize)]
pub struct ProviderConfig {
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub base_url: Option<String>,
    /// Name of the environment variable holding the API key. If unset the
    /// provider is treated as keyless (local models).
    #[serde(default)]
    pub key_env: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub timeout_secs: u64,
    #[serde(default = "default_retries")]
    pub retries: u32,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            kind: default_kind(),
            base_url: None,
            key_env: None,
            default_model: None,
            timeout_secs: 60,
            retries: default_retries(),
        }
    }
}

fn default_kind() -> String {
    "openai-compatible".into()
}
fn default_retries() -> u32 {
    2
}

#[derive(Debug, Clone, Deserialize)]
pub struct RuntimeConfig {
    /// Max tool-call rounds per agent run before forced synthesis.
    #[serde(default = "default_max_rounds")]
    pub max_tool_rounds: usize,
    /// Per-run wall-clock timeout in seconds.
    #[serde(default = "default_run_timeout")]
    pub run_timeout_secs: u64,
    /// SQLite database path (relative paths resolve against the config dir).
    #[serde(default = "default_db_path")]
    pub db_path: String,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            max_tool_rounds: default_max_rounds(),
            run_timeout_secs: default_run_timeout(),
            db_path: default_db_path(),
        }
    }
}

fn default_max_rounds() -> usize {
    6
}
fn default_run_timeout() -> u64 {
    300
}
fn default_db_path() -> String {
    "rawmate.db".into()
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct NetworkConfig {
    /// Official RawMate API base URL. Empty = offline-only mode.
    #[serde(default)]
    pub api_base_url: Option<String>,
    /// Env var holding the install/API token (rmt_...).
    #[serde(default)]
    pub token_env: Option<String>,
    /// Env var holding the admin token used by `rawmate token issue`.
    #[serde(default)]
    pub admin_token_env: Option<String>,
    /// Reserved for a future remote snapshot endpoint. The CLI does not download
    /// from this yet; use `[directory] snapshot_path` for offline search.
    #[serde(default)]
    pub snapshot_url: Option<String>,
    /// Extra hosts allowed for the built-in `http_get` tool (in addition to
    /// the built-in defaults example.com + rawmatecustom.com). Entries are
    /// hostnames; subdomains match via suffix.
    #[serde(default)]
    pub http_allow_hosts: Vec<String>,
}

/// Resolves the API key for a provider. Returns `None` for keyless providers.
/// The value is never logged.
pub fn resolve_api_key(provider: &ProviderConfig) -> Option<String> {
    let env_name = provider.key_env.as_deref()?;
    std::env::var(env_name)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

/// Default config file locations, in precedence order.
pub fn config_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = dirs_home() {
        paths.push(home.join(".rawmate").join("rawmate.toml"));
    }
    paths.push(PathBuf::from("rawmate.toml"));
    paths.push(PathBuf::from(".rawmate.toml"));
    paths
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Loads config: file then `RAWMATE_*` env overlay. The file is the first
/// existing of: `$RAWMATE_CONFIG` (when set and readable), then
/// [`config_candidates`]. Env overlay supports `RAWMATE_MODEL_DEFAULT_PROVIDER`,
/// `RAWMATE_MODEL_DEFAULT_MODEL`, `RAWMATE_NETWORK_API_BASE_URL`,
/// `RAWMATE_RUNTIME_DB_PATH`, `RAWMATE_DIRECTORY_SNAPSHOT`,
/// `RAWMATE_DIRECTORY_API_BASE_URL`, `RAWMATE_DIRECTORY_TOKEN_ENV`,
/// `RAWMATE_DATA_BASE_URL`, `RAWMATE_DATA_MODE`, `RAWMATE_DATA_API_BASE`,
/// `RAWMATE_DATA_TOKEN_ENV`,
/// `RAWMATE_DATA_ADMIN_TOKEN_ENV`, `RAWMATE_DATA_ORG_ID`,
/// `RAWMATE_DATA_DAILY_CAP_USD`, `RAWMATE_DATA_JOB_CEILING_USD`,
/// `RAWMATE_DATA_MIN_BALANCE_USD`, `RAWMATE_DATA_TIMEOUT_SECS`,
/// `RAWMATE_OUTREACH_EMAIL_HOST`, `RAWMATE_OUTREACH_EMAIL_PORT`,
/// `RAWMATE_OUTREACH_EMAIL_SECURITY`, `RAWMATE_OUTREACH_EMAIL_FROM_ADDR`,
/// `RAWMATE_MAILBOX_IMAP_HOST`, `RAWMATE_MAILBOX_IMAP_PORT`,
/// `RAWMATE_MAILBOX_USER_ENV`, `RAWMATE_MAILBOX_PASS_ENV`,
/// `RAWMATE_MAILBOX_MAILBOX`, `RAWMATE_MAILBOX_TLS`,
/// `RAWMATE_OS_SYNC_API_URL`, `RAWMATE_OS_SYNC_TOKEN_ENV`,
/// `RAWMATE_OS_SYNC_BATCH_SIZE`, `RAWMATE_MCP_AUTO_APPROVE`.
///
/// The data-provider overlay also honours the legacy `RAWMATE_TREG_*`
/// spellings as fallbacks (e.g. `RAWMATE_TREG_MODE` applies when
/// `RAWMATE_DATA_MODE` is unset) so older environments keep working.
pub fn load() -> anyhow::Result<Config> {
    let mut cfg = Config::default();
    // Explicit config path via env — useful for MCP/desktop hosts that spawn
    // `rawmate mcp` with a fixed argv and cannot rely on cwd discovery.
    let env_config = std::env::var("RAWMATE_CONFIG")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let mut candidates = Vec::new();
    if let Some(p) = env_config {
        candidates.push(p);
    }
    candidates.extend(config_candidates());
    for candidate in candidates {
        if candidate.is_file() {
            let text = std::fs::read_to_string(&candidate)?;
            cfg = toml::from_str::<Config>(&text)
                .map_err(|e| anyhow::anyhow!("invalid config {}: {e}", candidate.display()))?;
            tracing::debug!(path = %candidate.display(), "loaded config file");
            break;
        }
    }
    apply_env_overlay(&mut cfg);
    Ok(cfg)
}

fn apply_env_overlay(cfg: &mut Config) {
    if let Ok(v) = std::env::var("RAWMATE_MODEL_DEFAULT_PROVIDER") {
        if !v.is_empty() {
            cfg.model.default_provider = v;
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_MODEL_DEFAULT_MODEL") {
        if !v.is_empty() {
            cfg.model.default_model = Some(v);
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_NETWORK_API_BASE_URL") {
        if !v.is_empty() {
            cfg.network.api_base_url = Some(v.trim_end_matches('/').to_string());
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_RUNTIME_DB_PATH") {
        if !v.is_empty() {
            cfg.runtime.db_path = v;
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_DIRECTORY_SNAPSHOT") {
        if !v.is_empty() {
            cfg.directory.snapshot_path = Some(v);
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_DIRECTORY_API_BASE_URL") {
        if !v.is_empty() {
            cfg.directory.api_base_url = Some(v.trim_end_matches('/').to_string());
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_DIRECTORY_TOKEN_ENV") {
        if !v.is_empty() {
            cfg.directory.token_env = Some(v);
        }
    }
    // Data-provider overlay: `RAWMATE_DATA_*` wins; the legacy
    // `RAWMATE_TREG_*` spellings remain as fallback aliases.
    if let Some(v) = env_first(&["RAWMATE_DATA_BASE_URL", "RAWMATE_TREG_BASE_URL"]) {
        cfg.data_provider.base_url = Some(v.trim_end_matches('/').to_string());
    }
    if let Some(v) = env_first(&["RAWMATE_DATA_MODE", "RAWMATE_TREG_MODE"]) {
        match v.trim().to_lowercase().as_str() {
            "rawmate" | "proxy" => cfg.data_provider.mode = TregMode::Rawmate,
            "direct" => cfg.data_provider.mode = TregMode::Direct,
            _ => {} // unknown values keep the configured/file default
        }
    }
    if let Some(v) = env_first(&["RAWMATE_DATA_API_BASE", "RAWMATE_TREG_API_BASE"]) {
        if !v.trim().is_empty() {
            cfg.data_provider.api_base_url = Some(v.trim().trim_end_matches('/').to_string());
        }
    }
    if let Some(v) = env_first(&["RAWMATE_DATA_TOKEN_ENV", "RAWMATE_TREG_TOKEN_ENV"]) {
        cfg.data_provider.token_env = Some(v);
    }
    if let Some(v) = env_first(&[
        "RAWMATE_DATA_ADMIN_TOKEN_ENV",
        "RAWMATE_TREG_ADMIN_TOKEN_ENV",
    ]) {
        cfg.data_provider.admin_token_env = Some(v);
    }
    if let Some(v) = env_first(&["RAWMATE_DATA_ORG_ID", "RAWMATE_TREG_ORG_ID"]) {
        cfg.data_provider.org_id = Some(v);
    }
    if let Some(v) = env_first(&["RAWMATE_DATA_DAILY_CAP_USD", "RAWMATE_TREG_DAILY_CAP_USD"])
        .and_then(|v| v.parse::<f64>().ok())
    {
        cfg.data_provider.daily_cap_usd = Some(v);
    }
    if let Some(v) = env_first(&[
        "RAWMATE_DATA_JOB_CEILING_USD",
        "RAWMATE_TREG_JOB_CEILING_USD",
    ])
    .and_then(|v| v.parse::<f64>().ok())
    {
        cfg.data_provider.job_ceiling_usd = Some(v);
    }
    if let Some(v) = env_first(&[
        "RAWMATE_DATA_MIN_BALANCE_USD",
        "RAWMATE_TREG_MIN_BALANCE_USD",
    ])
    .and_then(|v| v.parse::<f64>().ok())
    {
        cfg.data_provider.min_balance_usd = Some(v);
    }
    if let Some(v) = env_first(&["RAWMATE_DATA_TIMEOUT_SECS", "RAWMATE_TREG_TIMEOUT_SECS"])
        .and_then(|v| v.parse::<u64>().ok())
    {
        cfg.data_provider.timeout_secs = Some(v);
    }
    if let Ok(v) = std::env::var("RAWMATE_OUTREACH_EMAIL_HOST") {
        if !v.is_empty() {
            cfg.outreach.email.host = Some(v);
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_OUTREACH_EMAIL_PORT") {
        if let Ok(n) = v.parse::<u16>() {
            cfg.outreach.email.port = Some(n);
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_OUTREACH_EMAIL_SECURITY") {
        if !v.is_empty() {
            cfg.outreach.email.security = Some(v);
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_OUTREACH_EMAIL_FROM_ADDR") {
        if !v.is_empty() {
            cfg.outreach.email.from_addr = Some(v);
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_MAILBOX_IMAP_HOST") {
        if !v.is_empty() {
            cfg.mailbox.imap_host = Some(v);
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_MAILBOX_IMAP_PORT") {
        if let Ok(n) = v.parse::<u16>() {
            cfg.mailbox.imap_port = Some(n);
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_MAILBOX_USER_ENV") {
        if !v.is_empty() {
            cfg.mailbox.user_env = Some(v);
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_MAILBOX_PASS_ENV") {
        if !v.is_empty() {
            cfg.mailbox.pass_env = Some(v);
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_MAILBOX_MAILBOX") {
        if !v.is_empty() {
            cfg.mailbox.mailbox = Some(v);
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_MAILBOX_TLS") {
        if !v.is_empty() {
            cfg.mailbox.tls = Some(v);
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_OS_SYNC_API_URL") {
        if !v.trim().is_empty() {
            cfg.os_sync.api_url = Some(v.trim().trim_end_matches('/').to_string());
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_OS_SYNC_TOKEN_ENV") {
        if !v.is_empty() {
            cfg.os_sync.token_env = v;
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_OS_SYNC_BATCH_SIZE") {
        if let Ok(n) = v.parse::<usize>() {
            cfg.os_sync.batch_size = n;
        }
    }
    if let Ok(v) = std::env::var("RAWMATE_MCP_AUTO_APPROVE") {
        match v.trim().to_lowercase().as_str() {
            "never" => cfg.mcp.auto_approve = McpAutoApprove::Never,
            "paid" => cfg.mcp.auto_approve = McpAutoApprove::Paid,
            "all" => cfg.mcp.auto_approve = McpAutoApprove::All,
            _ => {} // unknown values keep the configured/file default
        }
    }
}

/// Redacts secret-shaped strings from any text destined for logs/events.
/// Masks values of env vars whose names look secret (`*_API_KEY`, `*_TOKEN`,
/// `*_SECRET`, `*_KEY`) plus common token prefixes (`rmt_`, `sk-`).
pub fn redact_secrets(input: &str) -> String {
    let mut out = input.to_string();
    for (name, value) in std::env::vars() {
        let looks_secret = name.ends_with("_API_KEY")
            || name.ends_with("_TOKEN")
            || name.ends_with("_SECRET")
            || name.ends_with("_KEY");
        if looks_secret && value.len() >= 8 {
            out = out.replace(&value, "[REDACTED]");
        }
    }
    // Mask token-shaped substrings even if not in env (defensive).
    out = mask_prefixed(&out, "rmt_");
    out = mask_prefixed(&out, "sk-");
    out
}

fn mask_prefixed(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(prefix) {
        out.push_str(&rest[..idx]);
        out.push_str(prefix);
        let tail = &rest[idx + prefix.len()..];
        // token body: alnum/-/_ up to ~80 chars
        let body_len = tail
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .count();
        if body_len >= 8 {
            out.push_str("[REDACTED]");
            rest = &tail[body_len..];
        } else {
            out.push_str(&tail[..body_len]);
            rest = &tail[body_len..];
        }
    }
    out.push_str(rest);
    out
}

/// Expand a possibly-relative db path against the config file's directory.
pub fn resolve_db_path(cfg: &Config) -> PathBuf {
    let p = PathBuf::from(&cfg.runtime.db_path);
    if p.is_absolute() {
        p
    } else {
        // Prefer ~/.rawmate for relative paths so runs from any cwd share state.
        dirs_home()
            .map(|h| h.join(".rawmate").join(&p))
            .unwrap_or(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_toml() {
        let cfg: Config = toml::from_str(
            r#"
            [model]
            default_provider = "groq"
            default_model = "openai/gpt-oss-120b"

            [providers.groq]
            kind = "openai-compatible"
            base_url = "https://api.groq.com/openai/v1"
            key_env = "GROQ_API_KEY"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.model.default_provider, "groq");
        assert_eq!(cfg.providers["groq"].kind, "openai-compatible");
        assert_eq!(
            cfg.providers["groq"].key_env.as_deref(),
            Some("GROQ_API_KEY")
        );
        assert_eq!(cfg.runtime.max_tool_rounds, 6);
    }

    #[test]
    fn resolve_key_from_env() {
        std::env::set_var("RAWMATE_TEST_KEY_XYZ", "secret-value");
        let p = ProviderConfig {
            key_env: Some("RAWMATE_TEST_KEY_XYZ".into()),
            ..Default::default()
        };
        assert_eq!(resolve_api_key(&p).as_deref(), Some("secret-value"));
        std::env::remove_var("RAWMATE_TEST_KEY_XYZ");
    }

    #[test]
    fn keyless_provider_returns_none() {
        let p = ProviderConfig::default();
        assert!(resolve_api_key(&p).is_none());
    }

    #[test]
    fn directory_api_config_requires_both_halves() {
        let mut d = DirectoryConfig::default();
        assert!(d.api().is_none());
        d.api_base_url = Some("https://api.example.com/".into());
        assert!(d.api().is_none(), "token_env missing -> offline mode");
        d.token_env = Some(" ".into());
        assert!(d.api().is_none(), "blank token_env -> offline mode");
        d.token_env = Some("RAWMATE_TEST_DIR_TOKEN".into());
        let api = d.api().unwrap();
        assert_eq!(api.base_url, "https://api.example.com");
        assert_eq!(api.token_env, "RAWMATE_TEST_DIR_TOKEN");
        assert!(api.token().is_none(), "env var unset -> no token");
        std::env::set_var("RAWMATE_TEST_DIR_TOKEN", "rmt_secret");
        assert_eq!(api.token().as_deref(), Some("rmt_secret"));
        std::env::remove_var("RAWMATE_TEST_DIR_TOKEN");
    }

    #[test]
    fn directory_api_parses_from_toml() {
        let cfg: Config = toml::from_str(
            r#"
            [directory]
            snapshot_path = "snap.json.gz"
            api_base_url = "https://app.rawmate.com"
            token_env = "RAWMATE_DIRECTORY_API_TOKEN"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.directory.snapshot_path.as_deref(), Some("snap.json.gz"));
        let api = cfg.directory.api().unwrap();
        assert_eq!(api.base_url, "https://app.rawmate.com");
        assert_eq!(api.token_env, "RAWMATE_DIRECTORY_API_TOKEN");
    }

    #[test]
    fn data_provider_mode_and_api_base_parse_from_toml() {
        let cfg: Config = toml::from_str(
            r#"
            [data_provider]
            mode = "rawmate"
            api_base_url = "https://www.rawmatecustom.com/"
            token_env = "RAWMATE_TOKEN"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.data_provider.mode, TregMode::Rawmate);
        assert_eq!(
            cfg.data_provider.api_base_url.as_deref(),
            Some("https://www.rawmatecustom.com/")
        );
        assert_eq!(
            cfg.data_provider.token_env.as_deref(),
            Some("RAWMATE_TOKEN")
        );

        // Legacy [treg] section still parses via the serde alias.
        let legacy: Config = toml::from_str(
            r#"
            [treg]
            mode = "direct"
            token_env = "TREG_TOKEN"
            "#,
        )
        .unwrap();
        assert_eq!(legacy.data_provider.mode, TregMode::Direct);
        assert_eq!(
            legacy.data_provider.token_env.as_deref(),
            Some("TREG_TOKEN")
        );

        // Default mode is direct; unknown mode strings fail TOML parse
        // loudly rather than silently misrouting spend.
        let cfg: Config =
            toml::from_str("[data_provider]\nbase_url = \"https://treg.to\"").unwrap();
        assert_eq!(cfg.data_provider.mode, TregMode::Direct);
        assert!(toml::from_str::<Config>("[data_provider]\nmode = \"bogus\"").is_err());
    }

    #[test]
    fn outreach_email_parses_from_toml() {
        let cfg: Config = toml::from_str(
            r#"
            [outreach.email]
            host = "smtp.example.com"
            port = 2525
            user_env = "SMTP_USER"
            pass_env = "SMTP_PASS"
            from_addr = "agent@rawmate.local"
            security = "starttls"
            "#,
        )
        .unwrap();
        let s = OutreachEmailSettings::from_config(&cfg).unwrap();
        assert_eq!(s.host, "smtp.example.com");
        assert_eq!(s.port, 2525);
        assert_eq!(s.user_env, "SMTP_USER");
        assert_eq!(s.pass_env, "SMTP_PASS");
        assert_eq!(s.from_addr, "agent@rawmate.local");
        assert_eq!(s.security, EmailSecurity::StartTls);
    }

    #[test]
    fn outreach_email_requires_all_halves() {
        let mut cfg = Config::default();
        assert!(OutreachEmailSettings::from_config(&cfg).is_none());
        cfg.outreach.email.host = Some("smtp.example.com".into());
        cfg.outreach.email.user_env = Some("SMTP_USER".into());
        cfg.outreach.email.pass_env = Some("SMTP_PASS".into());
        // from_addr missing -> not configured
        assert!(OutreachEmailSettings::from_config(&cfg).is_none());
        cfg.outreach.email.from_addr = Some("agent@x".into());
        cfg.outreach.email.host = Some("  ".into());
        assert!(OutreachEmailSettings::from_config(&cfg).is_none());
        cfg.outreach.email.host = Some("smtp.example.com".into());
        let s = OutreachEmailSettings::from_config(&cfg).unwrap();
        assert_eq!(s.port, 587, "starttls default port");
        assert_eq!(s.security, EmailSecurity::StartTls);
    }

    #[test]
    fn outreach_email_security_and_port_defaults() {
        let base = |security: Option<&str>| Config {
            outreach: OutreachConfig {
                email: OutreachEmailConfig {
                    host: Some("h".into()),
                    user_env: Some("U".into()),
                    pass_env: Some("P".into()),
                    from_addr: Some("a@b.c".into()),
                    security: security.map(str::to_string),
                    port: None,
                },
            },
            ..Default::default()
        };
        assert_eq!(
            OutreachEmailSettings::from_config(&base(Some("tls")))
                .unwrap()
                .port,
            465
        );
        assert_eq!(
            OutreachEmailSettings::from_config(&base(Some("plain")))
                .unwrap()
                .port,
            25
        );
        // Unknown values fall back to the secure starttls default.
        let s = OutreachEmailSettings::from_config(&base(Some("bogus"))).unwrap();
        assert_eq!(s.security, EmailSecurity::StartTls);
        assert_eq!(s.port, 587);
    }

    #[test]
    fn mailbox_parses_from_toml() {
        let cfg: Config = toml::from_str(
            r#"
            [mailbox]
            imap_host = "imap.example.com"
            imap_port = 993
            user_env = "IMAP_USER"
            pass_env = "IMAP_PASS"
            mailbox = "Suppliers"
            tls = "starttls"
            "#,
        )
        .unwrap();
        let s = MailboxSettings::from_config(&cfg).unwrap();
        assert_eq!(s.imap_host, "imap.example.com");
        assert_eq!(s.imap_port, 993);
        assert_eq!(s.user_env, "IMAP_USER");
        assert_eq!(s.pass_env, "IMAP_PASS");
        assert_eq!(s.mailbox, "Suppliers");
        assert!(!s.implicit_tls, "starttls must disable implicit TLS");
    }

    #[test]
    fn mailbox_requires_host_and_both_env_names() {
        let mut cfg = Config::default();
        assert!(MailboxSettings::from_config(&cfg).is_none());
        cfg.mailbox.imap_host = Some("imap.example.com".into());
        cfg.mailbox.user_env = Some("IMAP_USER".into());
        cfg.mailbox.pass_env = Some("IMAP_PASS".into());
        let s = MailboxSettings::from_config(&cfg).unwrap();
        assert_eq!(s.imap_port, 993, "implicit TLS default port");
        assert!(s.implicit_tls);
        assert_eq!(s.mailbox, "INBOX");

        cfg.mailbox.imap_host = Some("   ".into());
        assert!(MailboxSettings::from_config(&cfg).is_none(), "blank host");
        cfg.mailbox.imap_host = Some("imap.example.com".into());
        cfg.mailbox.pass_env = Some("  ".into());
        assert!(
            MailboxSettings::from_config(&cfg).is_none(),
            "blank pass_env"
        );
        cfg.mailbox.pass_env = Some("IMAP_PASS".into());
        cfg.mailbox.user_env = Some("".into());
        assert!(
            MailboxSettings::from_config(&cfg).is_none(),
            "blank user_env"
        );
    }

    #[test]
    fn mailbox_defaults_and_tls_override() {
        let base = |tls: Option<&str>, port: Option<u16>| Config {
            mailbox: MailboxConfig {
                imap_host: Some("h".into()),
                imap_port: port,
                user_env: Some("U".into()),
                pass_env: Some("P".into()),
                mailbox: None,
                tls: tls.map(str::to_string),
            },
            ..Default::default()
        };
        assert_eq!(
            MailboxSettings::from_config(&base(None, None))
                .unwrap()
                .imap_port,
            993
        );
        assert!(
            MailboxSettings::from_config(&base(None, None))
                .unwrap()
                .implicit_tls
        );
        assert_eq!(
            MailboxSettings::from_config(&base(Some("starttls"), None))
                .unwrap()
                .imap_port,
            143
        );
        assert!(
            !MailboxSettings::from_config(&base(Some("starttls"), Some(993)))
                .unwrap()
                .implicit_tls
        );
        // Unknown TLS values fall back to the secure default.
        assert!(
            MailboxSettings::from_config(&base(Some("bogus"), None))
                .unwrap()
                .implicit_tls
        );
        // Explicit mailbox name wins over the INBOX default.
        let mut cfg = base(None, None);
        cfg.mailbox.mailbox = Some(" Quotes ".into());
        assert_eq!(
            MailboxSettings::from_config(&cfg).unwrap().mailbox,
            "Quotes"
        );
    }

    #[test]
    fn os_sync_parses_from_toml_with_defaults() {
        let cfg: Config = toml::from_str(
            r#"
            [os_sync]
            api_url = "https://os-sync.example.workers.dev/"
            "#,
        )
        .unwrap();
        let (url, env) = cfg.os_sync.endpoint().unwrap();
        assert_eq!(url, "https://os-sync.example.workers.dev");
        assert_eq!(env, "RAWMATE_OS_SYNC_TOKEN");
        assert_eq!(cfg.os_sync.batch_size, 200);

        // Fully specified.
        let cfg: Config = toml::from_str(
            r#"
            [os_sync]
            api_url = "https://os-sync.example.workers.dev"
            token_env = "MY_SYNC_TOKEN"
            batch_size = 50
            "#,
        )
        .unwrap();
        let (url, env) = cfg.os_sync.endpoint().unwrap();
        assert_eq!(url, "https://os-sync.example.workers.dev");
        assert_eq!(env, "MY_SYNC_TOKEN");
        assert_eq!(cfg.os_sync.batch_size, 50);
    }

    #[test]
    fn os_sync_endpoint_requires_url_and_trims() {
        let mut s = OsSyncConfig::default();
        assert!(s.endpoint().is_none(), "no api_url -> disabled");
        s.api_url = Some("   ".into());
        assert!(s.endpoint().is_none(), "blank api_url -> disabled");
        s.api_url = Some(" https://x.dev/ ".into());
        let (url, env) = s.endpoint().unwrap();
        assert_eq!(url, "https://x.dev");
        assert_eq!(env, "RAWMATE_OS_SYNC_TOKEN");
    }

    #[test]
    fn os_sync_blank_token_env_falls_back_to_default() {
        let s = OsSyncConfig {
            api_url: Some("https://x.dev".into()),
            token_env: "  ".into(),
            batch_size: 200,
        };
        assert_eq!(os_sync_token_env(&s), "RAWMATE_OS_SYNC_TOKEN");
        assert_eq!(s.endpoint().unwrap().1, "RAWMATE_OS_SYNC_TOKEN");
    }

    #[test]
    fn os_sync_token_resolves_from_env() {
        let s = OsSyncConfig {
            api_url: Some("https://x.dev".into()),
            token_env: "RAWMATE_TEST_OS_SYNC_TOKEN".into(),
            batch_size: 200,
        };
        assert!(s.token().is_none(), "env unset -> no token");
        std::env::set_var("RAWMATE_TEST_OS_SYNC_TOKEN", "sync-secret");
        assert_eq!(s.token().as_deref(), Some("sync-secret"));
        std::env::set_var("RAWMATE_TEST_OS_SYNC_TOKEN", "  ");
        assert!(s.token().is_none(), "blank token treated as unset");
        std::env::remove_var("RAWMATE_TEST_OS_SYNC_TOKEN");
    }
}
