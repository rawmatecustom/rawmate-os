//! Durable, resumable workflow engine for RawMate.
//!
//! A workflow is a JSON manifest (`schema_version "0.1.0"`) of declarative
//! steps: `tool_call`, `agent_run`, `delay`, `condition`, `parallel`, and
//! `handoff`. The engine executes steps with per-step/workflow timeouts,
//! retries with backoff and error-class filtering, cooperative
//! [`tokio::sync::CancellationToken`] cancellation, and persists every attempt
//! so a run can be resumed after a restart or after a human handoff.
//!
//! The engine deliberately does not depend on `rawmate-runtime` or the CLI:
//! agents are plugged in through [`AgentRunner`] and tools through
//! [`rawmate_agent_sdk::Tool`] (wrapped by [`SdkToolInvoker`] / the builder).
//!
//! Note: a single run future is not `Send` because parallel branches are polled
//! in-task with `FuturesUnordered`. Await it directly (or use a current-thread
//! runtime); do not `tokio::spawn` the run future on a multi-thread runtime.
//!
//! ```
//! use rawmate_workflow::manifest::{WorkflowManifest, Step, StepKind};
//! use rawmate_workflow::WorkflowEngine;
//! use serde_json::json;
//!
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! let manifest: WorkflowManifest = serde_json::from_value(json!({
//!     "schema_version": "0.1.0",
//!     "id": "example/simple",
//!     "version": "0.1.0",
//!     "steps": [
//!         { "id": "greet", "kind": "delay", "duration_secs": 0 }
//!     ]
//! }))?;
//! let engine = WorkflowEngine::builder().build()?;
//! let outcome = engine.run_manifest(&manifest, json!({})).await?;
//! assert!(outcome.success());
//! # Ok(())
//! # }
//! ```

pub mod error;
pub mod manifest;
pub mod store;

mod engine;
mod template;

pub use crate::engine::{
    classify_tool_error, AgentRunRequest, AgentRunResult, AgentRunner, AgentRunnerError,
    EngineBuilder, EngineConfig, PauseInfo, RunOutcome, SdkToolInvoker, ToolFailure, ToolInvoker,
    WorkflowEngine,
};
pub use crate::error::{EngineError, ErrorClass, StepError, RETRYABLE_CLASSES};
pub use crate::manifest::{
    execution_order, ApprovalRequirement, InputSpec, OnError, OnFailure, ResumeAs, RetryPolicy,
    Step, StepCommon, StepKind, StepRef, StepSpec, WorkflowManifest,
};
pub use crate::store::{
    JsonFileStore, MemoryStore, PersistedRun, RunContext, RunStatus, RunStore, StepMap, StepOutput,
    StepRecord, StepStatus, StoredRun,
};

/// Convenience alias for a workflow manifest parsed from JSON.
pub type WorkflowManifestJson = WorkflowManifest;
