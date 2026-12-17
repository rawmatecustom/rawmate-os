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

/// Loads config: file (first existing candidate) then `RAWMATE_*` env overlay.
/// Env overlay supports `RAWMATE_MODEL_DEFAULT_PROVIDER`,
/// `RAWMATE_MODEL_DEFAULT_MODEL`, `RAWMATE_NETWORK_API_BASE_URL`,
/// `RAWMATE_RUNTIME_DB_PATH`, `RAWMATE_DIRECTORY_SNAPSHOT`,
/// `RAWMATE_DIRECTORY_API_BASE_URL`, `RAWMATE_DIRECTORY_TOKEN_ENV`.
pub fn load() -> anyhow::Result<Config> {
    let mut cfg = Config::default();
    for candidate in config_candidates() {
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
}
