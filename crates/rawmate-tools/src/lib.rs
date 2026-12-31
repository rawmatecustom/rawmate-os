//! Built-in tools. These work fully offline: `directory_search` and
//! `company_profile` read a local snapshot, while the network tools (enrichment)
//! arrive in later phases behind the same trait.

pub mod commercial;
pub mod mailbox;
pub mod outreach;
pub mod treg;

use async_trait::async_trait;
use rawmate_agent_protocol::{
    EventEnvelope, LicenseScope, Provenance, ProvenanceMethod, Visibility,
};
use rawmate_agent_sdk::{Tool, ToolContext, ToolError};
use rawmate_directory::{company_json, DirectoryIndex, SearchQuery};
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

pub(crate) fn obj_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

pub(crate) fn arg_str(args: &Value, key: &str) -> Result<String, ToolError> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .ok_or_else(|| ToolError::InvalidArgs(format!("'{key}' must be a string")))
}

// ---------- echo ----------

pub struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }
    fn description(&self) -> &str {
        "Returns the input text unchanged. Useful for testing agent runs."
    }
    fn parameters(&self) -> Value {
        obj_schema(json!({"text": {"type": "string"}}), &["text"])
    }
    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
        Ok(json!({ "echo": arg_str(&args, "text")? }))
    }
}

// ---------- http_get ----------

/// Minimal GET-only HTTP tool. Hosts must be allowlisted at construction —
/// agents cannot reach arbitrary internal/metadata endpoints.
pub struct HttpGetTool {
    allowed_hosts: Vec<String>,
    client: reqwest::Client,
}

impl HttpGetTool {
    pub fn new(allowed_hosts: Vec<String>) -> Self {
        Self {
            allowed_hosts,
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
        }
    }

    pub fn allowed_hosts(&self) -> &[String] {
        &self.allowed_hosts
    }
}

/// Exact host or subdomain match. Entries are hostnames; `sub.example.com`
/// matches allowlist entry `example.com`.
fn is_allowed_host(host: &str, allowed: &[String]) -> bool {
    allowed
        .iter()
        .any(|h| host == h.as_str() || host.ends_with(&format!(".{h}")))
}

#[async_trait]
impl Tool for HttpGetTool {
    fn name(&self) -> &str {
        "http_get"
    }
    fn description(&self) -> &str {
        "Fetch a public URL (GET only, text response, truncated to 20k chars). Only allowlisted hosts."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({"url": {"type": "string", "description": "http(s) URL on an allowlisted host"}}),
            &["url"],
        )
    }
    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
        let url = arg_str(&args, "url")?;
        let parsed =
            reqwest::Url::parse(&url).map_err(|_| ToolError::InvalidArgs("invalid URL".into()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ToolError::InvalidArgs("only http/https".into()));
        }
        let host = parsed.host_str().unwrap_or("").to_lowercase();
        if !is_allowed_host(&host, &self.allowed_hosts) {
            return Err(ToolError::InvalidArgs(format!(
                "host '{host}' not allowlisted"
            )));
        }
        let res = self
            .client
            .get(parsed)
            .send()
            .await
            .map_err(|e| ToolError::Failed(format!("request failed: {e}")))?;
        let status = res.status();
        if !status.is_success() {
            return Err(ToolError::Failed(format!("HTTP {}", status)));
        }
        let text = res.text().await.unwrap_or_default();
        let truncated: String = text.chars().take(20_000).collect();
        Ok(json!({ "status": status.as_u16(), "body": truncated }))
    }
}

// ---------- emit_event ----------

/// Emits a validated event envelope into the local queue. The tool builds the
/// envelope itself so agents can only emit through the checked path.
pub struct EmitEventTool {
    installation_id: Option<String>,
}

impl EmitEventTool {
    pub fn new(installation_id: Option<String>) -> Self {
        Self { installation_id }
    }
}

#[async_trait]
impl Tool for EmitEventTool {
    fn name(&self) -> &str {
        "emit_event"
    }
    fn description(&self) -> &str {
        "Emit a structured event into the local RawMate event queue (synced to the network only when connected and permitted). event_type uses dotted names like company.discovered. visibility: private|shared|public — public requires license_scope attributed|public and never inferred data."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "event_type": {"type": "string", "description": "dotted event type, e.g. company.discovered"},
                "entity_type": {"type": "string", "description": "company|product|contact|demand|supplier|..."},
                "entity_id": {"type": "string", "description": "stable id: domain, slug, or key"},
                "payload": {"description": "event-specific JSON data"},
                "visibility": {"type": "string", "enum": ["private","shared","public"], "default": "private"},
                "license_scope": {"type": "string", "enum": ["private","attributed","public"], "default": "private"},
                "inferred": {"type": "boolean", "description": "true when payload is a model hypothesis, not an observation"},
                "confidence": {"type": "number", "description": "0-1"},
                "source_url": {"type": "string"},
            }),
            &["event_type", "entity_type", "entity_id", "payload"],
        )
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        let visibility = match arg_str(&args, "visibility")
            .unwrap_or_else(|_| "private".into())
            .as_str()
        {
            "private" => Visibility::Private,
            "shared" => Visibility::Shared,
            "public" => Visibility::Public,
            other => return Err(ToolError::InvalidArgs(format!("bad visibility '{other}'"))),
        };
        let license_scope = match arg_str(&args, "license_scope")
            .unwrap_or_else(|_| "private".into())
            .as_str()
        {
            "private" => LicenseScope::Private,
            "attributed" => LicenseScope::Attributed,
            "public" => LicenseScope::Public,
            other => {
                return Err(ToolError::InvalidArgs(format!(
                    "bad license_scope '{other}'"
                )))
            }
        };
        let inferred = args
            .get("inferred")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let confidence = args
            .get("confidence")
            .and_then(|v| v.as_f64())
            .map(|f| f as f32);
        let source_url = args
            .get("source_url")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let mut evidence_refs = Vec::new();
        if let Some(u) = source_url {
            evidence_refs.push(u);
        }

        let mut env = EventEnvelope::new(
            ctx.agent_id.clone(),
            Some(ctx.agent_version.clone()),
            arg_str(&args, "event_type")?,
            arg_str(&args, "entity_type")?,
            arg_str(&args, "entity_id")?,
            args.get("payload").cloned().unwrap_or(Value::Null),
            Provenance {
                source: format!("{}/{}", ctx.agent_id, ctx.agent_version),
                method: if inferred {
                    ProvenanceMethod::Inference
                } else {
                    ProvenanceMethod::UserInput
                },
                evidence_refs,
                confidence,
                inferred,
            },
            visibility,
        );
        env.license_scope = license_scope;
        env.installation_id = self.installation_id.clone();
        env.validate()
            .map_err(|e| ToolError::InvalidArgs(e.to_string()))?;

        ctx.events.emit(env).await.map_err(ToolError::Failed)?;
        Ok(json!({ "ok": true }))
    }
}

// ---------- request_approval ----------

/// Asks the human to approve a consequential action. Returns the decision;
/// agents should treat `approved:false` as a hard stop.
pub struct RequestApprovalTool;

#[async_trait]
impl Tool for RequestApprovalTool {
    fn name(&self) -> &str {
        "request_approval"
    }
    fn description(&self) -> &str {
        "Request explicit human approval before a consequential action (sending messages, spending money, committing to terms). Always call this BEFORE the gated action."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "action": {"type": "string", "description": "what will happen, e.g. send_email"},
                "detail": {"type": "string", "description": "full context the human needs to decide"},
            }),
            &["action", "detail"],
        )
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        let action = arg_str(&args, "action")?;
        let detail = arg_str(&args, "detail")?;
        let approved = ctx.approvals.request(&action, &detail).await;
        Ok(json!({ "approved": approved }))
    }
}

// ---------- random_uuid (utility for tests/examples) ----------

pub struct UuidTool;

#[async_trait]
impl Tool for UuidTool {
    fn name(&self) -> &str {
        "uuid"
    }
    fn description(&self) -> &str {
        "Generate a random UUID v4."
    }
    fn parameters(&self) -> Value {
        obj_schema(json!({}), &[])
    }
    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
        Ok(json!({ "uuid": Uuid::new_v4().to_string() }))
    }
}

// ---------- directory_search / company_profile ----------

pub(crate) fn optional_str(args: &Value, key: &str) -> Result<Option<String>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
        Some(_) => Err(ToolError::InvalidArgs(format!("'{key}' must be a string"))),
    }
}

fn arg_limit(args: &Value) -> Result<usize, ToolError> {
    match args.get("limit") {
        None | Some(Value::Null) => Ok(10),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(|v| v.clamp(1, 50) as usize)
            .ok_or_else(|| ToolError::InvalidArgs("'limit' must be an integer".into())),
        Some(_) => Err(ToolError::InvalidArgs("'limit' must be an integer".into())),
    }
}

fn arg_offset(args: &Value) -> Result<usize, ToolError> {
    match args.get("offset") {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(|v| v as usize)
            .ok_or_else(|| ToolError::InvalidArgs("'offset' must be an integer".into())),
        Some(_) => Err(ToolError::InvalidArgs("'offset' must be an integer".into())),
    }
}

fn directory_not_configured() -> ToolError {
    ToolError::Failed(
        "directory snapshot not configured; set [directory] snapshot_path or RAWMATE_DIRECTORY_SNAPSHOT".into(),
    )
}

/// Search the local directory. Requires a loaded snapshot; it never returns
/// empty results silently when no data is configured.
pub struct DirectorySearchTool {
    index: Option<Arc<DirectoryIndex>>,
}

impl DirectorySearchTool {
    pub fn new(index: Option<Arc<DirectoryIndex>>) -> Self {
        Self { index }
    }
}

#[async_trait]
impl Tool for DirectorySearchTool {
    fn name(&self) -> &str {
        "directory_search"
    }

    fn description(&self) -> &str {
        "Search the local RawMate directory for companies/suppliers by keywords, country, state, or category. Returns up to `limit` matches with their public directory fields. Fails if no directory snapshot is configured."
    }

    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "query": {
                    "type": "string",
                    "description": "Keywords matched against name, categories, products, and location",
                    "minLength": 1
                },
                "country": {
                    "type": "string",
                    "description": "ISO country code, e.g. US or IN"
                },
                "state": {
                    "type": "string",
                    "description": "State/province code (e.g. CA) or name"
                },
                "category": {
                    "type": "string",
                    "description": "Category fragment, e.g. packaging or hotel soap"
                },
                "company_type": {
                    "type": "string",
                    "description": "Company type filter, e.g. supplier or buyer"
                },
                "limit": {
                    "type": "integer",
                    "description": "Max results (1-50, default 10)",
                    "minimum": 1,
                    "maximum": 50,
                    "default": 10
                },
                "offset": {
                    "type": "integer",
                    "description": "0-based result offset for pagination",
                    "minimum": 0,
                    "default": 0
                }
            }),
            &["query"],
        )
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
        let index = self.index.as_ref().ok_or_else(directory_not_configured)?;
        let query_text = arg_str(&args, "query")?;
        let offset = arg_offset(&args)?;
        let limit = arg_limit(&args)?;
        let results = index.search_scored(&SearchQuery {
            text: query_text.clone(),
            country: optional_str(&args, "country")?,
            state: optional_str(&args, "state")?,
            category: optional_str(&args, "category")?,
            company_type: optional_str(&args, "company_type")?,
            limit,
            offset,
        });

        Ok(json!({
            "query": query_text,
            "count": results.len(),
            "offset": offset,
            "limit": limit,
            "results": results
                .iter()
                .map(|(score, c)| company_json(c, Some(*score)))
                .collect::<Vec<_>>()
        }))
    }
}

/// Look up one company by id, slug, or website domain.
pub struct CompanyProfileTool {
    index: Option<Arc<DirectoryIndex>>,
}

impl CompanyProfileTool {
    pub fn new(index: Option<Arc<DirectoryIndex>>) -> Self {
        Self { index }
    }
}

#[async_trait]
impl Tool for CompanyProfileTool {
    fn name(&self) -> &str {
        "company_profile"
    }

    fn description(&self) -> &str {
        "Look up one company by id, slug, or website domain. Returns the full stored directory record, or {\"found\": false} when the key is not in the configured snapshot."
    }

    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "key": {
                    "type": "string",
                    "description": "Company id, slug, or website domain (scheme/www/path ignored)"
                }
            }),
            &["key"],
        )
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
        let index = self.index.as_ref().ok_or_else(directory_not_configured)?;
        let key = arg_str(&args, "key")?;
        match index.get(&key) {
            Some(company) => Ok(json!({
                "found": true,
                "company": company_json(company, None),
                "source": "local-directory-snapshot"
            })),
            None => Ok(json!({
                "found": false,
                "key": key,
                "message": "No company with that id, slug, or domain in the configured snapshot."
            })),
        }
    }
}

/// Built-in http_get hosts plus any configured extras.
pub fn default_http_hosts(http_extra_hosts: Vec<String>) -> Vec<String> {
    let mut hosts = vec!["example.com".to_string(), "rawmatecustom.com".to_string()];
    hosts.extend(http_extra_hosts);
    hosts
}

/// The default tool registry.
///
/// `data_provider`/`outreach`/`mailbox` are `Option`s for flexibility, but
/// callers should always pass `Some(...)` when configured — the clients are
/// cheap to build and the tools fail loudly (`is_configured()` / in-band
/// `not_configured` results) when credentials don't resolve. When `None` the
/// data-provider/outreach tools are NOT registered, so an agent that declares
/// them gets an honest `unknown_tool`/`tool_not_declared` instead of a
/// silent stub. `mail_check` is always registered: when no mailbox is
/// configured it returns an in-band `mailbox is not configured: set
/// [mailbox] ...` error rather than pretending the tool is unavailable.
/// `memory` backs the local commercial records (RFQs, quotes, negotiation
/// sessions) — quote-intake/negotiation tools are always registered because
/// they are pure local KV, like the directory tools.
pub fn default_tools(
    installation_id: Option<String>,
    directory: Option<Arc<DirectoryIndex>>,
    http_extra_hosts: Vec<String>,
    data_provider: Option<Arc<rawmate_treg::TregClient>>,
    outreach: Option<Arc<outreach::SmtpMailer>>,
    memory: Arc<rawmate_memory::Memory>,
    mailbox: Option<Arc<mailbox::MailboxClient>>,
) -> Vec<Arc<dyn Tool>> {
    let http_hosts = default_http_hosts(http_extra_hosts);
    let store = commercial::CommercialStore::new(memory, installation_id.clone());
    let mut tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(EchoTool),
        Arc::new(UuidTool),
        Arc::new(EmitEventTool::new(installation_id.clone())),
        Arc::new(RequestApprovalTool),
        Arc::new(HttpGetTool::new(http_hosts)),
        Arc::new(DirectorySearchTool::new(directory.clone())),
        Arc::new(CompanyProfileTool { index: directory }),
    ];
    tools.extend(commercial::commercial_tools(store));
    if let Some(client) = data_provider {
        tools.push(Arc::new(treg::TregCatalogSearchTool::new(client.clone())));
        tools.push(Arc::new(treg::TregCallTool::new(client.clone())));
        tools.push(Arc::new(treg::CompanyEnrichTool::new(
            client.clone(),
            installation_id.clone(),
        )));
        tools.push(Arc::new(treg::CompanyEnrichBatchTool::new(
            client,
            installation_id.clone(),
        )));
    }
    if let Some(mailer) = outreach {
        tools.push(Arc::new(outreach::SendEmailTool::new(
            mailer,
            installation_id,
        )));
    }
    // Always registered; returns a clear configuration error when unset.
    tools.push(Arc::new(mailbox::MailCheckTool::new(mailbox)));
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawmate_agent_sdk::{ApprovalGate, EventSink};
    use rawmate_directory::{Company, DirectoryIndex, Snapshot};
    use std::sync::Mutex;

    struct CollectEvents(Mutex<Vec<EventEnvelope>>);
    #[async_trait]
    impl EventSink for CollectEvents {
        async fn emit(&self, e: EventEnvelope) -> Result<(), String> {
            self.0.lock().unwrap().push(e);
            Ok(())
        }
    }
    struct ApproveAll;
    #[async_trait]
    impl ApprovalGate for ApproveAll {
        async fn request(&self, _a: &str, _d: &str) -> bool {
            true
        }
    }

    fn ctx() -> ToolContext {
        ToolContext {
            agent_id: "test".into(),
            agent_version: "0.1.0".into(),
            events: Arc::new(CollectEvents(Mutex::new(vec![]))),
            approvals: Arc::new(ApproveAll),
            http: reqwest::Client::new(),
        }
    }

    #[tokio::test]
    async fn echo_tool() {
        let t = EchoTool;
        let out = t.execute(json!({"text":"hi"}), &ctx()).await.unwrap();
        assert_eq!(out["echo"], "hi");
    }

    #[tokio::test]
    async fn emit_event_validates() {
        let t = EmitEventTool::new(None);
        // inferred + public must be rejected
        let bad = t
            .execute(
                json!({
                    "event_type":"company.discovered","entity_type":"company","entity_id":"x.com",
                    "payload":{},"visibility":"public","license_scope":"public","inferred":true
                }),
                &ctx(),
            )
            .await;
        assert!(bad.is_err());
        // private observed event ok
        let good = t
            .execute(
                json!({
                    "event_type":"company.discovered","entity_type":"company","entity_id":"x.com",
                    "payload":{"name":"X"},"visibility":"private"
                }),
                &ctx(),
            )
            .await;
        assert!(good.is_ok());
    }

    #[tokio::test]
    async fn http_get_blocks_non_allowlisted() {
        let t = HttpGetTool::new(vec!["allowed.com".into()]);
        let err = t.execute(json!({"url":"https://evil.com/x"}), &ctx()).await;
        assert!(err.is_err());
    }

    #[test]
    fn http_allow_hosts_match_exact_and_subdomains() {
        let allowed = vec!["example.com".into(), "partner.example".into()];
        assert!(is_allowed_host("example.com", &allowed));
        assert!(is_allowed_host("sub.partner.example", &allowed));
        assert!(!is_allowed_host("partner.example.evil.com", &allowed));
        assert!(!is_allowed_host("evil.com", &allowed));
    }

    #[test]
    fn default_http_hosts_include_extras() {
        let hosts = default_http_hosts(vec!["partner.example".into()]);
        assert!(hosts.iter().any(|h| h == "partner.example"));
        assert!(hosts.iter().any(|h| h == "rawmatecustom.com"));
        assert!(hosts.iter().any(|h| h == "example.com"));
    }

    #[tokio::test]
    async fn default_tools_http_get_allows_configured_host() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let response =
                "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nokhello";
            stream.write_all(response.as_bytes()).unwrap();
        });

        let tools = default_tools(
            None,
            None,
            vec!["127.0.0.1".into()],
            None,
            None,
            Arc::new(rawmate_memory::Memory::in_memory().unwrap()),
            None,
        );
        let http = tools
            .iter()
            .find(|t| t.name() == "http_get")
            .expect("http_get registered");
        let out = http
            .execute(json!({"url": format!("http://{addr}/")}), &ctx())
            .await
            .unwrap();

        assert_eq!(out["status"], 200);
        assert_eq!(out["body"], "okhello");
        server.join().unwrap();
    }

    fn test_index() -> DirectoryIndex {
        DirectoryIndex::from_snapshot(Snapshot {
            version: 1,
            generated_at: Some("2026-12-16T00:00:00Z".into()),
            companies: vec![
                Company {
                    id: "c1".into(),
                    slug: "anil-soap".into(),
                    company_name: "Anil Soap Industries".into(),
                    country: Some("IN".into()),
                    state_code: Some("MH".into()),
                    categories: vec!["hotel soap toiletries".into()],
                    products: vec!["Bath Soap".into()],
                    website: Some("https://www.anilsoapindustries.co.in".into()),
                    ..Default::default()
                },
                Company {
                    id: "c2".into(),
                    slug: "berenz-packaging".into(),
                    company_name: "Berenz Packaging Corporation".into(),
                    country: Some("US".into()),
                    state_code: Some("WI".into()),
                    categories: vec!["corrugated packaging boxes".into()],
                    products: vec!["Boxes".into()],
                    website: Some("https://berenzpackaging.com".into()),
                    ..Default::default()
                },
                Company {
                    id: "c3".into(),
                    slug: "test-buyer".into(),
                    company_name: "Test Buyer LLC".into(),
                    company_type: Some("buyer".into()),
                    country: Some("IN".into()),
                    ..Default::default()
                },
            ],
        })
    }

    #[tokio::test]
    async fn directory_search_returns_ranked_matches() {
        let t = DirectorySearchTool::new(Some(Arc::new(test_index())));
        let out = t
            .execute(json!({"query": "soap", "country": "IN"}), &ctx())
            .await
            .unwrap();
        assert_eq!(out["count"].as_u64(), Some(1));
        assert_eq!(out["results"][0]["company_name"], "Anil Soap Industries");
        assert!(out["results"][0]["score"].is_number());
    }

    #[tokio::test]
    async fn directory_search_supports_offset_and_company_type() {
        let t = DirectorySearchTool::new(Some(Arc::new(test_index())));

        let buyers = t
            .execute(json!({"query": "test", "company_type": "buyer"}), &ctx())
            .await
            .unwrap();
        assert_eq!(buyers["count"].as_u64(), Some(1));
        assert_eq!(buyers["results"][0]["company_name"], "Test Buyer LLC");

        let suppliers = t
            .execute(json!({"query": "test", "company_type": "supplier"}), &ctx())
            .await
            .unwrap();
        assert_eq!(suppliers["count"].as_u64(), Some(0));

        let beyond_page = t
            .execute(json!({"query": "soap", "offset": 1}), &ctx())
            .await
            .unwrap();
        assert_eq!(beyond_page["count"].as_u64(), Some(0));
        assert_eq!(beyond_page["offset"].as_u64(), Some(1));
    }

    #[tokio::test]
    async fn directory_search_without_snapshot_fails_clearly() {
        let t = DirectorySearchTool::new(None);
        let err = t
            .execute(json!({"query": "soap"}), &ctx())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not configured"));
    }

    #[tokio::test]
    async fn company_profile_by_domain_and_missing_key() {
        let t = CompanyProfileTool::new(Some(Arc::new(test_index())));
        let out = t
            .execute(
                json!({"key": "https://www.berenzpackaging.com/about"}),
                &ctx(),
            )
            .await
            .unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["company"]["slug"], "berenz-packaging");

        let out = t.execute(json!({"key": "nobody"}), &ctx()).await.unwrap();
        assert_eq!(out["found"], false);
    }
}
