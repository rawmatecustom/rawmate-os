//! Error types for the workflow engine.
//!
//! Error classes drive retry decisions: only `timeout`, `rate_limited` and
//! `transient` are retryable by default. Everything else (validation,
//! undeclared tools, denied approvals, unknown agents) is surfaced to the
//! caller immediately so a retry cannot repeat the same deterministic failure.

use serde::{Deserialize, Serialize};

/// Classification of a step/run failure.
///
/// Wire format is snake_case (`rate_limited`, `tool_not_declared`, ...) and is
/// what manifests put in `retry_on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    /// A deadline elapsed (step or workflow).
    Timeout,
    /// The upstream asked the caller to slow down / returned HTTP 429.
    RateLimited,
    /// A transient failure worth another attempt: 5xx, network blip, model overload.
    Transient,
    /// Bad input, unresolved template, invalid agent output, etc. Deterministic.
    Validation,
    /// The step called a tool that the engine has not registered.
    ToolNotDeclared,
    /// A human (or `--yes` deny-all) refused an approval request.
    ApprovalDenied,
    /// A payment/provider action needs a separate non-retryable path.
    PaymentRequired,
    /// The referenced agent manifest/agent does not exist.
    AgentNotFound,
    /// Cooperative cancellation was observed.
    Cancelled,
    /// Unexpected engine/internal failure. Not automatically retried.
    Internal,
}

impl ErrorClass {
    /// Classes that are eligible for retry when listed in `retry_on`.
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            ErrorClass::Timeout | ErrorClass::RateLimited | ErrorClass::Transient
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ErrorClass::Timeout => "timeout",
            ErrorClass::RateLimited => "rate_limited",
            ErrorClass::Transient => "transient",
            ErrorClass::Validation => "validation",
            ErrorClass::ToolNotDeclared => "tool_not_declared",
            ErrorClass::ApprovalDenied => "approval_denied",
            ErrorClass::PaymentRequired => "payment_required",
            ErrorClass::AgentNotFound => "agent_not_found",
            ErrorClass::Cancelled => "cancelled",
            ErrorClass::Internal => "internal",
        }
    }
}

impl std::fmt::Display for ErrorClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub const RETRYABLE_CLASSES: [ErrorClass; 3] = [
    ErrorClass::Timeout,
    ErrorClass::RateLimited,
    ErrorClass::Transient,
];

/// A failure produced while executing one step attempt.
///
/// `attempt` is the attempt number that failed; the engine uses it for
/// backoff selection and stores it on the step record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepError {
    pub class: ErrorClass,
    pub message: String,
    pub step_id: String,
    pub attempt: u32,
}

impl StepError {
    pub fn new(
        class: ErrorClass,
        message: impl Into<String>,
        step_id: impl Into<String>,
        attempt: u32,
    ) -> Self {
        Self {
            class,
            message: message.into(),
            step_id: step_id.into(),
            attempt,
        }
    }

    pub fn with_attempt(mut self, attempt: u32) -> Self {
        self.attempt = attempt;
        self
    }

    pub fn is_retryable(&self) -> bool {
        self.class.is_retryable()
    }
}

impl std::fmt::Display for StepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "step '{}' attempt {}: {}: {}",
            self.step_id, self.attempt, self.class, self.message
        )
    }
}

impl std::error::Error for StepError {}

/// Top-level engine errors. Step failures are normally surfaced through
/// [`crate::RunOutcome`] (status `failed`) rather than this enum; this type is
/// for manifest/store/state errors that prevent execution entirely.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("invalid workflow manifest: {0}")]
    Manifest(String),
    #[error("template error: {0}")]
    Template(String),
    #[error("workflow run '{0}' not found")]
    RunNotFound(String),
    #[error("workflow run '{0}' is paused at a handoff; pass the handoff input to resume")]
    RunPaused(String),
    #[error("resuming run '{0}' requires a handoff input")]
    ResumeInputRequired(String),
    #[error("workflow run '{0}' is already executing")]
    RunBusy(String),
    #[error("no agent runner configured (builder.agent_runner(...))")]
    AgentRunnerMissing,
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("internal engine error: {0}")]
    Internal(String),
}

impl From<EngineError> for StepError {
    fn from(error: EngineError) -> Self {
        StepError::new(ErrorClass::Internal, error.to_string(), "engine", 0)
    }
}

impl From<StepError> for EngineError {
    fn from(error: StepError) -> Self {
        EngineError::Internal(format!(
            "step '{}' attempt {}: {} ({})",
            error.step_id, error.attempt, error.message, error.class
        ))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("IO error for {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("failed to encode run for {id}: {source}")]
    Encode {
        id: String,
        source: serde_json::Error,
    },
    #[error("failed to decode run {id}: {source}")]
    Decode {
        id: String,
        source: serde_json::Error,
    },
    #[error("run '{id}' is corrupt: {source}")]
    Corrupt {
        id: String,
        source: serde_json::Error,
    },
}

impl From<std::io::Error> for StoreError {
    fn from(source: std::io::Error) -> Self {
        StoreError::Io {
            path: "<unknown>".into(),
            source,
        }
    }
}
