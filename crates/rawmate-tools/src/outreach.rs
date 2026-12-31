//! First outbound channel: approval-gated SMTP email via `lettre`.
//!
//! [`SmtpMailer`] is built from [`rawmate_config::OutreachEmailSettings`] —
//! credentials live ONLY in the env vars named by `user_env`/`pass_env` and
//! are resolved at send time; they are never stored in config, logged, or put
//! in tool args. [`SendEmailTool`] (`send_email`) ALWAYS goes through the
//! [`ApprovalGate`] before any SMTP traffic — a denied approval returns
//! `{approved:false}` and sends nothing. Successful sends emit one private
//! `outreach.email_sent` event (entity_type `contact`).

use crate::{arg_str, obj_schema, optional_str};
use async_trait::async_trait;
use lettre::{
    message::{header::ContentType, MultiPart, SinglePart},
    transport::smtp::authentication::Credentials,
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
};
use rawmate_agent_protocol::{
    EventEnvelope, LicenseScope, Provenance, ProvenanceMethod, Visibility,
};
use rawmate_agent_sdk::{Tool, ToolContext, ToolError};
use rawmate_config::{resolve_env_nonempty, EmailSecurity, OutreachEmailSettings};
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

/// Errors from the SMTP path. Messages never contain credential material.
#[derive(Debug, thiserror::Error)]
pub enum OutreachError {
    /// A configured credential env var (`user_env`/`pass_env`) is unset/empty.
    #[error("outreach email credential env var '{0}' is not set")]
    MissingCredentials(String),
    /// `from`/`to`/`cc` could not be parsed as a mailbox.
    #[error("invalid email address: {0}")]
    InvalidAddress(String),
    /// SMTP transport or message-build failure (lettre error text).
    #[error("smtp send failed: {0}")]
    Send(String),
}

/// SMTP mailer resolved from `[outreach.email]` config. Holds only settings
/// (env var names); credentials are resolved per send.
pub struct SmtpMailer {
    settings: OutreachEmailSettings,
}

impl SmtpMailer {
    pub fn new(settings: OutreachEmailSettings) -> Self {
        Self { settings }
    }

    /// Build a mailer from config, or `None` when `[outreach.email]` is
    /// incomplete (channel off → `send_email` is not registered).
    pub fn from_config(cfg: &rawmate_config::Config) -> Option<Self> {
        OutreachEmailSettings::from_config(cfg).map(Self::new)
    }

    /// SMTP host for diagnostics (never credentials).
    pub fn host(&self) -> &str {
        &self.settings.host
    }

    /// Send one email. Returns the `Message-ID` on success.
    ///
    /// `body_html` produces a `multipart/alternative` message (plain + html);
    /// without it the body is sent as `text/plain`.
    pub async fn send(
        &self,
        to: &str,
        cc: Option<&str>,
        subject: &str,
        body_text: &str,
        body_html: Option<&str>,
    ) -> Result<String, OutreachError> {
        let user = resolve_env_nonempty(&self.settings.user_env)
            .ok_or_else(|| OutreachError::MissingCredentials(self.settings.user_env.clone()))?;
        let pass = resolve_env_nonempty(&self.settings.pass_env)
            .ok_or_else(|| OutreachError::MissingCredentials(self.settings.pass_env.clone()))?;

        let from: lettre::message::Mailbox = self
            .settings
            .from_addr
            .parse()
            .map_err(|_| OutreachError::InvalidAddress(self.settings.from_addr.clone()))?;
        let to_addr: lettre::message::Mailbox = to
            .parse()
            .map_err(|_| OutreachError::InvalidAddress(to.to_string()))?;
        let cc_addr = cc
            .map(|c| {
                c.parse::<lettre::message::Mailbox>()
                    .map_err(|_| OutreachError::InvalidAddress(c.to_string()))
            })
            .transpose()?;

        // Deterministic-ish unique id; returned to the caller for the event.
        let message_id = format!("{}@rawmate-os.local", Uuid::new_v4());

        let mut builder = Message::builder()
            .from(from)
            .to(to_addr)
            .subject(subject.to_string())
            .message_id(Some(message_id.clone()));
        if let Some(cc) = cc_addr {
            builder = builder.cc(cc);
        }
        let message = match body_html {
            Some(html) => builder
                .multipart(
                    MultiPart::alternative()
                        .singlepart(SinglePart::plain(body_text.to_string()))
                        .singlepart(SinglePart::html(html.to_string())),
                )
                .map_err(|e| OutreachError::Send(e.to_string()))?,
            None => builder
                .header(ContentType::TEXT_PLAIN)
                .body(body_text.to_string())
                .map_err(|e| OutreachError::Send(e.to_string()))?,
        };

        let creds = Credentials::new(user, pass);
        let builder = match self.settings.security {
            EmailSecurity::Tls => AsyncSmtpTransport::<Tokio1Executor>::relay(&self.settings.host)
                .map_err(|e| OutreachError::Send(e.to_string()))?,
            EmailSecurity::StartTls => {
                AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&self.settings.host)
                    .map_err(|e| OutreachError::Send(e.to_string()))?
            }
            EmailSecurity::Plain => {
                AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(self.settings.host.clone())
            }
        };
        let transport = builder.port(self.settings.port).credentials(creds).build();

        transport
            .send(message)
            .await
            .map_err(|e| OutreachError::Send(e.to_string()))?;
        Ok(message_id)
    }
}

/// Truncate free text for the human approval prompt.
fn trunc_text(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

// ---------- send_email ----------

/// Approval-gated outbound email. Single recipient per call; the agent must
/// request approval BEFORE any SMTP traffic and treat `approved:false` as a
/// hard stop.
pub struct SendEmailTool {
    mailer: Arc<SmtpMailer>,
    installation_id: Option<String>,
}

impl SendEmailTool {
    pub fn new(mailer: Arc<SmtpMailer>, installation_id: Option<String>) -> Self {
        Self {
            mailer,
            installation_id,
        }
    }
}

#[async_trait]
impl Tool for SendEmailTool {
    fn name(&self) -> &str {
        "send_email"
    }
    fn description(&self) -> &str {
        "Send one outbound email via the configured SMTP relay ([outreach.email]). Real-world side effect — ALWAYS requests human approval first; denied returns {approved:false} and sends nothing. Single recipient (cc optional); body_html produces a multipart/alternative message."
    }
    fn parameters(&self) -> Value {
        obj_schema(
            json!({
                "to": {"type": "string", "description": "Recipient email address", "minLength": 3},
                "subject": {"type": "string", "description": "Email subject", "minLength": 1},
                "body_text": {"type": "string", "description": "Plain-text body", "minLength": 1},
                "body_html": {"type": "string", "description": "Optional HTML body (sent as multipart/alternative)"},
                "cc": {"type": "string", "description": "Optional single cc address"}
            }),
            &["to", "subject", "body_text"],
        )
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<Value, ToolError> {
        let to = arg_str(&args, "to")?;
        let subject = arg_str(&args, "subject")?;
        let body_text = arg_str(&args, "body_text")?;
        let body_html = optional_str(&args, "body_html")?;
        let cc = optional_str(&args, "cc")?;

        let detail = format!(
            "outreach.send_email to={to} cc={} subject={subject} body={}",
            cc.as_deref().unwrap_or("none"),
            trunc_text(&body_text, 500),
        );
        if !ctx.approvals.request("outreach.send_email", &detail).await {
            return Ok(json!({ "approved": false, "error": "approval denied" }));
        }

        let message_id = self
            .mailer
            .send(
                &to,
                cc.as_deref(),
                &subject,
                &body_text,
                body_html.as_deref(),
            )
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;

        // One private event per sent email. Sink failures are telemetry-only.
        let mut env = EventEnvelope::new(
            ctx.agent_id.clone(),
            Some(ctx.agent_version.clone()),
            "outreach.email_sent",
            "contact",
            to.clone(),
            json!({
                "to": to,
                "subject": subject,
                "message_id": message_id,
            }),
            Provenance {
                source: format!("{}/{}", ctx.agent_id, ctx.agent_version),
                method: ProvenanceMethod::Other,
                evidence_refs: Vec::new(),
                confidence: None,
                inferred: false,
            },
            Visibility::Private,
        );
        env.license_scope = LicenseScope::Private;
        env.installation_id = self.installation_id.clone();
        if let Err(e) = env.validate() {
            tracing::warn!("outreach.email_sent envelope invalid: {e}");
        } else if let Err(e) = ctx.events.emit(env).await {
            tracing::warn!("outreach.email_sent event emit failed: {e}");
        }

        Ok(json!({
            "approved": true,
            "ok": true,
            "message_id": message_id,
        }))
    }
}

// ---------------------------------------------------------------------------
// Tests — arg validation + approval gating only; no real SMTP handshake.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use rawmate_agent_sdk::{AlwaysApprove, AlwaysDeny, ApprovalGate, CollectingSink};
    use serde_json::json;

    fn mailer_with_envs() -> Arc<SmtpMailer> {
        let settings = OutreachEmailSettings {
            host: "127.0.0.1".into(),
            port: 1, // never reached in these tests
            user_env: "RAWMATE_TOOLS_OUTREACH_TEST_USER".into(),
            pass_env: "RAWMATE_TOOLS_OUTREACH_TEST_PASS".into(),
            from_addr: "agent@rawmate.local".into(),
            security: EmailSecurity::Plain,
        };
        std::env::set_var("RAWMATE_TOOLS_OUTREACH_TEST_USER", "u");
        std::env::set_var("RAWMATE_TOOLS_OUTREACH_TEST_PASS", "p");
        Arc::new(SmtpMailer::new(settings))
    }

    fn ctx_with(gate: Arc<dyn ApprovalGate>) -> (ToolContext, Arc<CollectingSink>) {
        let sink = Arc::new(CollectingSink::default());
        (
            ToolContext {
                agent_id: "test-agent".into(),
                agent_version: "0.1.0".into(),
                events: sink.clone(),
                approvals: gate,
                http: reqwest::Client::new(),
            },
            sink,
        )
    }

    #[tokio::test]
    async fn send_email_requires_args() {
        let tool = SendEmailTool::new(mailer_with_envs(), None);
        let (ctx, _) = ctx_with(Arc::new(AlwaysApprove));
        assert!(tool.execute(json!({}), &ctx).await.is_err());
        assert!(tool
            .execute(json!({"to": "a@b.c", "subject": "s"}), &ctx)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn send_email_denied_approval_never_sends() {
        let tool = SendEmailTool::new(mailer_with_envs(), None);
        let (ctx, sink) = ctx_with(Arc::new(AlwaysDeny));
        let out = tool
            .execute(
                json!({
                    "to": "buyer@example.com",
                    "subject": "RFQ follow-up",
                    "body_text": "hello there"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(out["approved"], false);
        assert!(sink.is_empty());
    }

    #[tokio::test]
    async fn send_email_missing_credentials_fails_loudly() {
        let env = "RAWMATE_TOOLS_OUTREACH_UNSET";
        std::env::remove_var(env);
        let settings = OutreachEmailSettings {
            host: "127.0.0.1".into(),
            port: 1,
            user_env: env.into(),
            pass_env: "RAWMATE_TOOLS_OUTREACH_UNSET2".into(),
            from_addr: "agent@rawmate.local".into(),
            security: EmailSecurity::Plain,
        };
        let tool = SendEmailTool::new(Arc::new(SmtpMailer::new(settings)), None);
        let (ctx, _) = ctx_with(Arc::new(AlwaysApprove));
        let err = tool
            .execute(
                json!({"to": "a@b.c", "subject": "s", "body_text": "b"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not set"), "{err}");
    }

    #[tokio::test]
    async fn mailer_from_config_none_when_incomplete() {
        assert!(SmtpMailer::from_config(&rawmate_config::Config::default()).is_none());
    }
}
