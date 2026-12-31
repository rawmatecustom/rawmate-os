//! Inbound quote intake: poll a mailbox for supplier replies over IMAP.
//!
//! [`MailboxClient`] is built from [`rawmate_config::MailboxSettings`] —
//! credentials live ONLY in the env vars named by `user_env`/`pass_env` and
//! are resolved at call time; they are never stored, logged, or put in tool
//! args. [`MailCheckTool`] (`mail_check`) fetches matching messages and returns
//! their headers plus a text body. It never marks messages read unless the
//! caller explicitly passes `mark_seen: true`.

use crate::obj_schema;
use async_imap::{imap_proto::types::Address, Authenticator, Client, Session};
use async_trait::async_trait;
use base64::Engine;
use futures::StreamExt;
use rawmate_agent_sdk::{Tool, ToolContext, ToolError};
use rawmate_config::MailboxSettings;
use rustls::pki_types::ServerName;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_rustls::client::{TlsConnector, TlsStream};

/// Whole-fetch ceiling (connect, login, select, search, fetch, store).
const IMAP_TIMEOUT: Duration = Duration::from_secs(30);
/// Body text cap returned to the agent (~4k chars).
const BODY_CHARS: usize = 4_000;
/// Default page size for `mail_check`.
const DEFAULT_LIMIT: usize = 20;
/// Hard maximum for `limit` (clamped, not rejected).
const MAX_LIMIT: usize = 50;

// ---------------------------------------------------------------------------
// Errors — messages never contain credentials.
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum MailboxError {
    #[error("mailbox credential env var '{0}' is not set")]
    MissingCredentials(String),
    #[error("imap connect to {0}:{1} failed: {2}")]
    Connect(String, u16, String),
    #[error("imap tls handshake failed: {0}")]
    Tls(String),
    #[error("imap login failed: {0}")]
    Auth(String),
    #[error("imap error: {0}")]
    Imap(String),
    #[error("imap mailbox '{0}' could not be selected")]
    Mailbox(String),
    #[error("imap fetch failed: {0}")]
    Fetch(String),
    #[error("imap timed out after {0}s")]
    Timeout(u64),
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// IMAP client resolved from `[mailbox]` config. Holds only settings (env var
/// names); credentials are resolved per call.
pub struct MailboxClient {
    settings: MailboxSettings,
}

impl MailboxClient {
    pub fn new(settings: MailboxSettings) -> Self {
        Self { settings }
    }

    /// Build a client from config, or `None` when `[mailbox]` is incomplete
    /// (channel off → `mail_check` returns a clear configuration error).
    pub fn from_config(cfg: &rawmate_config::Config) -> Option<Self> {
        MailboxSettings::from_config(cfg).map(Self::new)
    }

    pub fn settings(&self) -> &MailboxSettings {
        &self.settings
    }

    /// Host:port plus TLS mode for `rawmate doctor` (never credentials).
    pub fn endpoint(&self) -> String {
        format!(
            "{}:{} ({})",
            self.settings.imap_host,
            self.settings.imap_port,
            if self.settings.implicit_tls {
                "implicit_tls"
            } else {
                "starttls"
            }
        )
    }

    /// Fetch matching messages. `unseen_only` defaults to true at the tool
    /// layer; `since_uid` is exclusive (return UIDs strictly greater than it).
    /// `mark_seen` must be requested explicitly — the default is false and the
    /// tool never sets \Seen on its own.
    pub async fn fetch(
        &self,
        unseen_only: bool,
        limit: usize,
        since_uid: Option<u32>,
        mark_seen: bool,
    ) -> Result<Vec<MailMessage>, MailboxError> {
        match tokio::time::timeout(
            IMAP_TIMEOUT,
            self.fetch_inner(unseen_only, limit, since_uid, mark_seen),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(MailboxError::Timeout(IMAP_TIMEOUT.as_secs())),
        }
    }

    async fn fetch_inner(
        &self,
        unseen_only: bool,
        limit: usize,
        since_uid: Option<u32>,
        mark_seen: bool,
    ) -> Result<Vec<MailMessage>, MailboxError> {
        let mut session = open_session(&self.settings).await?;
        let result = (async {
            session
                .select(&self.settings.mailbox)
                .await
                .map_err(|_| MailboxError::Mailbox(self.settings.mailbox.clone()))?;

            let uids = gather_uids(&mut session, unseen_only, since_uid, limit).await?;
            if uids.is_empty() {
                return Ok(Vec::new());
            }
            let messages = fetch_uids(&mut session, &uids).await?;
            if mark_seen {
                store_seen(&mut session, &uids).await?;
            }
            Ok(messages)
        })
        .await;
        let _ = session.logout().await;
        result
    }
}

async fn gather_uids(
    session: &mut Session<TlsStream<TcpStream>>,
    unseen_only: bool,
    since_uid: Option<u32>,
    limit: usize,
) -> Result<Vec<u32>, MailboxError> {
    let search = if unseen_only { "UNSEEN" } else { "ALL" };
    let found = session
        .uid_search(search)
        .await
        .map_err(|e| MailboxError::Imap(e.to_string()))?;
    let mut uids: Vec<u32> = found.into_iter().collect();
    uids.sort_unstable();
    if let Some(since) = since_uid {
        uids.retain(|u| *u > since);
    }
    uids.truncate(limit);
    Ok(uids)
}

fn uid_set(uids: &[u32]) -> String {
    uids.iter()
        .map(|u| u.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

async fn fetch_uids(
    session: &mut Session<TlsStream<TcpStream>>,
    uids: &[u32],
) -> Result<Vec<MailMessage>, MailboxError> {
    let set = uid_set(uids);
    let mut stream = session
        .uid_fetch(&set, "UID FLAGS BODY.PEEK[]")
        .await
        .map_err(|e| MailboxError::Imap(e.to_string()))?;

    let mut out = Vec::with_capacity(uids.len());
    while let Some(item) = stream.next().await {
        let fetch = item.map_err(|e| MailboxError::Imap(e.to_string()))?;
        let uid = fetch
            .uid
            .ok_or_else(|| MailboxError::Fetch("FETCH response missing UID".into()))?;
        let raw = fetch
            .body()
            .ok_or_else(|| MailboxError::Fetch("FETCH response missing BODY[]".into()))?;
        let envelope = fetch.envelope();
        let from = envelope
            .and_then(|e| e.from.as_ref())
            .and_then(|addrs| addrs.first())
            .map(format_address)
            .unwrap_or_default();
        let subject = envelope
            .and_then(|e| e.subject.as_ref())
            .map(|b| String::from_utf8_lossy(b).trim().to_string())
            .unwrap_or_default();
        let date = envelope
            .and_then(|e| e.date.as_ref())
            .map(|b| String::from_utf8_lossy(b).trim().to_string())
            .unwrap_or_default();
        out.push(MailMessage {
            uid,
            from,
            subject,
            date,
            body_text: extract_body_text(raw),
        });
        if out.len() >= uids.len() {
            break;
        }
    }
    Ok(out)
}

async fn store_seen(
    session: &mut Session<TlsStream<TcpStream>>,
    uids: &[u32],
) -> Result<(), MailboxError> {
    let set = uid_set(uids);
    let mut stream = session
        .uid_store(&set, "+FLAGS (\\Seen)")
        .await
        .map_err(|e| MailboxError::Imap(e.to_string()))?;
    // Drain the response stream so the STORE completes before LOGOUT.
    while stream.next().await.is_some() {}
    Ok(())
}

// ---------------------------------------------------------------------------
// TLS + auth (credentials resolved here, per call)
// ---------------------------------------------------------------------------

fn tls_connector() -> Result<TlsConnector, MailboxError> {
    let mut roots = rustls::RootCertStore::empty();
    let roots_result = rustls_native_certs::load_native_certs();
    let certs = roots_result.certs;
    for cert in certs {
        roots
            .add(cert)
            .map_err(|e| MailboxError::Tls(format!("invalid root certificate: {e}")))?;
    }
    if roots.is_empty() {
        return Err(MailboxError::Tls(
            "system root certificates unavailable".into(),
        ));
    }
    #[allow(deprecated)] // rustls 0.23.49: ring default_provider lacks PQ KEMs; fine for IMAP TLS.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| MailboxError::Tls(format!("rustls protocols: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

fn credentials(settings: &MailboxSettings) -> Result<(String, String), MailboxError> {
    let user = rawmate_config::resolve_env_nonempty(&settings.user_env)
        .ok_or_else(|| MailboxError::MissingCredentials(settings.user_env.clone()))?;
    let pass = rawmate_config::resolve_env_nonempty(&settings.pass_env)
        .ok_or_else(|| MailboxError::MissingCredentials(settings.pass_env.clone()))?;
    Ok((user, pass))
}

async fn open_session(
    settings: &MailboxSettings,
) -> Result<Session<TlsStream<TcpStream>>, MailboxError> {
    let (user, pass) = credentials(settings)?;
    let connector = tls_connector()?;
    let tcp = TcpStream::connect((settings.imap_host.as_str(), settings.imap_port))
        .await
        .map_err(|e| {
            MailboxError::Connect(
                settings.imap_host.clone(),
                settings.imap_port,
                e.to_string(),
            )
        })?;
    let _ = tcp.set_nodelay(true);
    let server_name = ServerName::try_from(settings.imap_host.clone()).map_err(|_| {
        MailboxError::Tls(format!("invalid TLS server name '{}'", settings.imap_host))
    })?;

    let client = if settings.implicit_tls {
        let tls = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| MailboxError::Tls(e.to_string()))?;
        let mut client = Client::new(tls);
        read_greeting(&mut client).await?;
        client
    } else {
        let mut client = Client::new(tcp);
        read_greeting(&mut client).await?;
        client
            .run_command_and_check_ok("STARTTLS", None)
            .await
            .map_err(|e| MailboxError::Imap(format!("STARTTLS: {e}")))?;
        let inner = client.into_inner();
        let tls = connector
            .connect(server_name, inner)
            .await
            .map_err(|e| MailboxError::Tls(e.to_string()))?;
        Client::new(tls)
    };

    client
        .authenticate(
            "LOGIN",
            LoginAuthenticator {
                user,
                pass,
                step: 0,
            },
        )
        .await
        .map_err(|(e, _)| MailboxError::Auth(e.to_string()))
}

async fn read_greeting<T>(client: &mut Client<T>) -> Result<(), MailboxError>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    match client.read_response().await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(MailboxError::Imap(
            "connection closed before the server greeting".into(),
        )),
        Err(e) => Err(MailboxError::Imap(format!("greeting: {e}"))),
    }
}

/// AUTHENTICATE LOGIN handler: answers the two server challenges with the
/// raw (non-base64) username/password; async-imap base64-encodes them. Used
/// instead of `Client::login`, which interpolates credentials into the LOGIN
/// command and breaks on spaces/quotes.
struct LoginAuthenticator {
    user: String,
    pass: String,
    step: u8,
}

impl Authenticator for LoginAuthenticator {
    type Response = String;

    fn process(&mut self, _challenge: &[u8]) -> String {
        self.step = self.step.saturating_add(1);
        if self.step == 1 {
            self.user.clone()
        } else {
            self.pass.clone()
        }
    }
}

// ---------------------------------------------------------------------------
// Message shape + body extraction
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize)]
pub struct MailMessage {
    pub uid: u32,
    pub from: String,
    pub subject: String,
    pub date: String,
    /// Plain-text body, HTML stripped if needed, truncated to ~4000 chars.
    pub body_text: String,
}

fn format_address(address: &Address<'_>) -> String {
    let mailbox = address
        .mailbox
        .as_ref()
        .map(|b| String::from_utf8_lossy(b))
        .unwrap_or_default();
    let host = address
        .host
        .as_ref()
        .map(|b| String::from_utf8_lossy(b))
        .unwrap_or_default();
    let addr = if mailbox.is_empty() {
        host.to_string()
    } else {
        format!("{mailbox}@{host}")
    };
    match address.name.as_ref() {
        Some(name) if !name.is_empty() => {
            format!("{} <{}>", String::from_utf8_lossy(name), addr)
        }
        _ => addr,
    }
}

/// Split an RFC 822 message into headers and the raw body (no MIME decoding).
fn split_headers(raw: &[u8]) -> (String, &[u8]) {
    let crlf = raw.windows(4).position(|w| w == b"\r\n\r\n");
    let lf = raw.windows(2).position(|w| w == b"\n\n");
    let (split, skipped) = match crlf {
        Some(i) => (i, 4),
        None => match lf {
            Some(i) => (i, 2),
            None => return (String::from_utf8_lossy(raw).into_owned(), &[][..]),
        },
    };
    (
        String::from_utf8_lossy(&raw[..split]).into_owned(),
        &raw[split + skipped..],
    )
}

/// Parse header lines into lowercase-name/value pairs; continuation lines are
/// appended to the previous field.
fn parse_headers(headers: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut last: Option<usize> = None;
    for line in headers.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(idx) = last {
                if let Some((_, value)) = out.get_mut(idx) {
                    value.push(' ');
                    value.push_str(line.trim());
                }
            }
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            out.push((name.trim().to_lowercase(), value.trim().to_string()));
            last = Some(out.len() - 1);
        }
    }
    out
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn media_type(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

/// Read a MIME parameter (`charset=...`, `boundary=...`) from a header value.
fn mime_param(content_type: &str, key: &str) -> Option<String> {
    let key = key.to_lowercase();
    for part in content_type.split(';').skip(1) {
        let (k, v) = part.split_once('=')?;
        if k.trim().to_lowercase() == key {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(v);
            return Some(v.to_string());
        }
    }
    None
}

fn decode_transfer(body: &[u8], content_transfer_encoding: &str) -> Vec<u8> {
    match content_transfer_encoding.trim().to_lowercase().as_str() {
        "base64" => {
            let compact: Vec<u8> = body
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            base64::engine::general_purpose::STANDARD
                .decode(&compact)
                .or_else(|_| base64::engine::general_purpose::STANDARD.decode(&compact))
                .unwrap_or_else(|_| body.to_vec())
        }
        "quoted-printable" => decode_quoted_printable(body),
        _ => body.to_vec(),
    }
}

fn decode_quoted_printable(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let mut i = 0;
    while i < body.len() {
        if body[i] == b'=' {
            // Soft line break: "=<CR><LF>" (or "=\n").
            if i + 1 < body.len()
                && body[i + 1] == b'\r'
                && i + 2 < body.len()
                && body[i + 2] == b'\n'
            {
                i += 3;
                continue;
            }
            if i + 1 < body.len() && body[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            // "=XX" hex escape.
            if i + 2 < body.len() + 1 && i + 3 <= body.len() {
                if let Ok(hex) = std::str::from_utf8(&body[i + 1..i + 3]) {
                    if let Ok(byte) = u8::from_str_radix(hex, 16) {
                        out.push(byte);
                        i += 3;
                        continue;
                    }
                }
            }
            out.push(b'=');
            i += 1;
        } else {
            out.push(body[i]);
            i += 1;
        }
    }
    out
}

fn decode_charset(bytes: &[u8], charset: &str) -> String {
    let cs = charset.to_lowercase();
    if cs.contains("iso-8859-1")
        || cs.contains("latin1")
        || cs.contains("windows-1252")
        || cs.contains("latin-1")
    {
        // Approximate single-byte charsets; UTF-8/ASCII stay lossless.
        bytes.iter().map(|&b| b as char).collect()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn part_text(headers: &str, body: &[u8]) -> Option<String> {
    let parsed = parse_headers(headers);
    let content_type = header(&parsed, "content-type").unwrap_or("text/plain");
    let media = media_type(content_type);
    if !media.starts_with("text/plain") && !media.starts_with("text/html") {
        return None;
    }
    let encoding = header(&parsed, "content-transfer-encoding").unwrap_or("7bit");
    let bytes = decode_transfer(body, encoding);
    let charset = mime_param(content_type, "charset").unwrap_or_else(|| "utf-8".into());
    let text = decode_charset(&bytes, &charset);
    Some(if media.contains("html") {
        strip_html(&text)
    } else {
        text
    })
}

/// Extract the readable text from a full RFC 822 message: prefers the first
/// text/plain part, falls back to text/html with tags stripped.
fn extract_body_text(raw: &[u8]) -> String {
    let (headers, body) = split_headers(raw);
    let parsed = parse_headers(&headers);
    let content_type = header(&parsed, "content-type").unwrap_or("text/plain");
    let boundary = mime_param(content_type, "boundary");

    let text = if media_type(content_type).starts_with("multipart/") {
        match boundary {
            Some(boundary) => multipart_text(body, &boundary),
            None => String::new(),
        }
    } else {
        part_text(&headers, body).unwrap_or_default()
    };

    truncate_chars(text.trim(), BODY_CHARS)
}

fn multipart_text(body: &[u8], boundary: &str) -> String {
    let delimiter = format!("--{boundary}");
    let text = String::from_utf8_lossy(body);
    let mut plain: Option<String> = None;
    let mut html: Option<String> = None;

    for chunk in text.split(&delimiter).skip(1) {
        // Each chunk starts with CRLF and ends before the next delimiter.
        let chunk = chunk.strip_prefix("\r\n").unwrap_or(chunk);
        let chunk = chunk.strip_suffix("--").unwrap_or(chunk);
        let Some(headers_end) = chunk.find("\r\n\r\n").or_else(|| chunk.find("\n\n")) else {
            continue;
        };
        let sep_len = if chunk[headers_end..].starts_with("\r\n\r\n") {
            4
        } else {
            2
        };
        let headers = &chunk[..headers_end];
        let body = &chunk[headers_end + sep_len..];
        let part_headers = parse_headers(headers);
        let Some(part) = part_text(headers, body.as_bytes()) else {
            continue;
        };
        let content_type = header(&part_headers, "content-type").unwrap_or("");
        if media_type(content_type).starts_with("text/plain") && plain.is_none() {
            plain = Some(part);
        } else if media_type(content_type).starts_with("text/html") && html.is_none() {
            html = Some(part);
        }
    }

    plain.or(html).unwrap_or_default()
}

fn strip_html(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    let mut skip_block = false;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let end = input[i..]
                .find('>')
                .map(|p| i + p + 1)
                .unwrap_or(bytes.len());
            let tag = &input[i..end];
            let lower = tag.to_lowercase();
            if lower.starts_with("<script") || lower.starts_with("<style") {
                skip_block = true;
            } else if skip_block && (lower.starts_with("</script") || lower.starts_with("</style"))
            {
                skip_block = false;
            } else {
                // Keep inline text readable: a tag between text nodes becomes
                // a single space.
                out.push(' ');
            }
            i = end;
            continue;
        }
        if skip_block {
            i += 1;
            continue;
        }
        match input[i..].find('<') {
            Some(pos) => {
                out.push_str(&input[i..i + pos]);
                i += pos;
            }
            None => {
                out.push_str(&input[i..]);
                break;
            }
        }
    }
    let stripped = decode_entities(&out);
    // Collapse the whitespace introduced by tag separators and markup lines.
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_entities(input: &str) -> String {
    let mut out = input.to_string();
    for (entity, replacement) in [
        ("&nbsp;", " "),
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&apos;", "'"),
    ] {
        out = out.replace(entity, replacement);
    }
    out
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    text.chars().take(max).collect()
}

// ---------------------------------------------------------------------------
// mail_check
// ---------------------------------------------------------------------------

/// Parse and validate `mail_check` args. `limit` is clamped to 1-50; the rest
/// are strict so a bad argument fails loudly instead of silently defaulting.
pub fn parse_mail_check_args(args: &Value) -> Result<(bool, usize, Option<u32>, bool), ToolError> {
    let unseen_only = match args.get("unseen_only") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(v)) => *v,
        Some(_) => {
            return Err(ToolError::InvalidArgs(
                "'unseen_only' must be a boolean".into(),
            ))
        }
    };
    let limit = match args.get("limit") {
        None | Some(Value::Null) => DEFAULT_LIMIT,
        Some(Value::Number(n)) => n
            .as_u64()
            .map(|v| v.clamp(1, MAX_LIMIT as u64) as usize)
            .ok_or_else(|| ToolError::InvalidArgs("'limit' must be a positive integer".into()))?,
        Some(_) => return Err(ToolError::InvalidArgs("'limit' must be an integer".into())),
    };
    let since_uid = match args.get("since_uid") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            let v = n.as_u64().ok_or_else(|| {
                ToolError::InvalidArgs("'since_uid' must be a non-negative integer".into())
            })?;
            if v > u32::MAX as u64 {
                return Err(ToolError::InvalidArgs(
                    "'since_uid' must be a non-negative integer".into(),
                ));
            }
            Some(v as u32)
        }
        Some(_) => {
            return Err(ToolError::InvalidArgs(
                "'since_uid' must be a non-negative integer".into(),
            ))
        }
    };
    let mark_seen = match args.get("mark_seen") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(v)) => *v,
        Some(_) => {
            return Err(ToolError::InvalidArgs(
                "'mark_seen' must be a boolean".into(),
            ))
        }
    };
    Ok((unseen_only, limit, since_uid, mark_seen))
}

/// Poll a mailbox for supplier replies. Read-only unless `mark_seen: true` is
/// passed explicitly. Returns up to `limit` messages with UID, From, Subject,
/// Date and a ~4k-char text body.
pub struct MailCheckTool {
    client: Option<Arc<MailboxClient>>,
}

impl MailCheckTool {
    pub fn new(client: Option<Arc<MailboxClient>>) -> Self {
        Self { client }
    }

    fn not_configured() -> ToolError {
        ToolError::Failed(
            "mailbox is not configured: set [mailbox] imap_host, user_env and pass_env in rawmate.toml (or RAWMATE_MAILBOX_* env vars)".into(),
        )
    }
}

#[async_trait]
impl Tool for MailCheckTool {
    fn name(&self) -> &str {
        "mail_check"
    }

    fn description(&self) -> &str {
        "Poll a configured IMAP mailbox ([mailbox]) for supplier replies. Returns up to `limit` messages with uid, from, subject, date and a ~4000-char text body. Read-only unless mark_seen:true is passed explicitly (default false — never marks mail read unless asked). Fails clearly when the mailbox is not configured or the connection/auth fails."
    }

    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "unseen_only": {
                    "type": "boolean",
                    "description": "Only return messages without the \\Seen flag (default true)",
                    "default": true
                },
                "limit": {
                    "type": "integer",
                    "description": "Max messages to return (1-50, default 20; values are clamped)",
                    "minimum": 1,
                    "maximum": 50,
                    "default": 20
                },
                "since_uid": {
                    "type": "integer",
                    "description": "Only return messages with UID greater than this value (exclusive)",
                    "minimum": 0
                },
                "mark_seen": {
                    "type": "boolean",
                    "description": "Mark fetched messages as read (\\Seen) after fetching. Default false: never mark read unless asked.",
                    "default": false
                }
            }),
            &[],
        )
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<Value, ToolError> {
        let (unseen_only, limit, since_uid, mark_seen) = parse_mail_check_args(&args)?;
        let client = self.client.as_ref().ok_or_else(Self::not_configured)?;
        let messages = client
            .fetch(unseen_only, limit, since_uid, mark_seen)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        Ok(json!({
            "mailbox": client.settings().mailbox,
            "count": messages.len(),
            "marked_seen": mark_seen && !messages.is_empty(),
            "messages": messages,
        }))
    }
}

// ---------------------------------------------------------------------------
// Tests — arg validation, resolver, MIME parsing. No real IMAP.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_defaults_and_clamping() {
        assert_eq!(
            parse_mail_check_args(&json!({})).unwrap(),
            (true, DEFAULT_LIMIT, None, false)
        );
        assert_eq!(
            parse_mail_check_args(&json!({"unseen_only": false, "limit": 5, "mark_seen": true}))
                .unwrap(),
            (false, 5, None, true)
        );
        assert_eq!(parse_mail_check_args(&json!({"limit": 0})).unwrap().1, 1);
        assert_eq!(
            parse_mail_check_args(&json!({"limit": 999})).unwrap().1,
            MAX_LIMIT
        );
        assert_eq!(
            parse_mail_check_args(&json!({"since_uid": 42})).unwrap().2,
            Some(42)
        );
        assert_eq!(
            parse_mail_check_args(&json!({"since_uid": 0})).unwrap().2,
            Some(0)
        );
        assert!(parse_mail_check_args(&json!({"limit": "20"})).is_err());
        assert!(parse_mail_check_args(&json!({"unseen_only": "yes"})).is_err());
        assert!(parse_mail_check_args(&json!({"mark_seen": 1})).is_err());
        assert!(parse_mail_check_args(&json!({"since_uid": -1})).is_err());
        assert!(parse_mail_check_args(&json!({"since_uid": 5000000000u64})).is_err());
    }

    #[tokio::test]
    async fn not_configured_error_is_explicit() {
        let tool = MailCheckTool::new(None);
        let ctx = ToolContext {
            agent_id: "test".into(),
            agent_version: "0.1.0".into(),
            events: Arc::new(rawmate_agent_sdk::CollectingSink::default()),
            approvals: Arc::new(rawmate_agent_sdk::AlwaysApprove),
            http: reqwest::Client::new(),
        };
        let err = tool.execute(json!({}), &ctx).await.unwrap_err();
        assert!(
            err.to_string().contains("mailbox is not configured"),
            "{err}"
        );
        assert!(err.to_string().contains("[mailbox]"), "{err}");
    }

    #[test]
    fn body_extraction_plain() {
        let raw = b"From: supplier@example.com\r\nSubject: Quote\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello, here is our quote.";
        assert_eq!(extract_body_text(raw), "Hello, here is our quote.");
    }

    #[test]
    fn body_extraction_multipart_prefers_plain() {
        let raw = b"From: supplier@example.com\r\nSubject: Quote\r\nContent-Type: multipart/alternative; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 7bit\r\n\r\nPlain text quote.\r\n--b1\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<html><body><p>HTML quote.</p></body></html>\r\n--b1--\r\n";
        assert_eq!(extract_body_text(raw), "Plain text quote.");
    }

    #[test]
    fn body_extraction_skips_attachments() {
        let raw = b"Content-Type: multipart/mixed; boundary=b2\r\n\r\n--b2\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"quote.pdf\"\r\n\r\n%PDF-1.4 fake\r\n--b2\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nQuoted: 100 units.\r\n--b2--\r\n";
        assert_eq!(extract_body_text(raw), "Quoted: 100 units.");
    }

    #[test]
    fn body_extraction_base64_and_qp() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"Base64 body text.");
        let raw = format!(
            "Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{b64}"
        );
        assert_eq!(extract_body_text(raw.as_bytes()), "Base64 body text.");

        let qp = "Content-Type: text/plain\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nLine one=\r\nline two =20 with =41 and =E2=82=AC.";
        assert_eq!(
            extract_body_text(qp.as_bytes()),
            "Line oneline two   with A and €."
        );
    }

    #[test]
    fn body_extraction_html_only_strips_tags() {
        let raw = b"Content-Type: text/html; charset=utf-8\r\n\r\n<html><body><h1>Quote</h1><p>Price: 100 USD</p></body></html>";
        assert_eq!(extract_body_text(raw), "Quote Price: 100 USD");
    }

    #[test]
    fn body_extraction_truncates_to_4000_chars() {
        let raw = format!("Content-Type: text/plain\r\n\r\n{}", "x".repeat(10_000));
        let out = extract_body_text(raw.as_bytes());
        assert_eq!(out.chars().count(), 4_000);
    }

    #[test]
    fn split_headers_handles_crlf_and_lf() {
        let (h, b) = split_headers(b"Subject: x\r\n\r\nbody");
        assert_eq!(h, "Subject: x");
        assert_eq!(b, &b"body"[..]);
        let (h, b) = split_headers(b"Subject: y\n\nbody");
        assert_eq!(h, "Subject: y");
        assert_eq!(b, &b"body"[..]);
    }
}
