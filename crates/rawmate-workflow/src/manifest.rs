//! Workflow manifest model, JSON schema validation, and input checking.
//!
//! A manifest is a JSON document with `schema_version == "0.1.0"`. Validation
//! is structural (no external JSON Schema engine): it enforces required
//! fields, unique step ids, resolvable `after`/`then`/`else` references,
//! per-kind fields, and acycical dependencies. `WorkflowManifest::parse` is
//! the entry point used by the engine and (later) the CLI.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{EngineError, ErrorClass};

pub const SCHEMA_VERSION: &str = "0.1.0";
pub const DEFAULT_STEP_TIMEOUT_SECS: u64 = 300;

fn default_version() -> String {
    SCHEMA_VERSION.to_string()
}

fn default_true() -> bool {
    true
}

// ---------------------------------------------------------------- manifest

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowManifest {
    pub schema_version: String,
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default)]
    pub inputs: BTreeMap<String, InputSpec>,
    pub steps: Vec<Step>,
    #[serde(default)]
    pub on_failure: OnFailure,
    /// Workflow-wide deadline; 0/absent means no workflow timeout.
    #[serde(default, rename = "timeout_secs")]
    pub timeout_secs: Option<u64>,
}

impl WorkflowManifest {
    pub fn parse(json: &str) -> Result<Self, EngineError> {
        let manifest: Self = serde_json::from_str(json)
            .map_err(|e| EngineError::Manifest(format!("invalid workflow JSON: {e}")))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn from_value(value: Value) -> Result<Self, EngineError> {
        let manifest: Self = serde_json::from_value(value)
            .map_err(|e| EngineError::Manifest(format!("invalid workflow JSON: {e}")))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Validate the manifest contract. Returns the first problem found.
    pub fn validate(&self) -> Result<(), EngineError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(EngineError::Manifest(format!(
                "unsupported schema_version '{}' (expected '{}')",
                self.schema_version, SCHEMA_VERSION
            )));
        }
        if self.id.trim().is_empty() {
            return Err(EngineError::Manifest("workflow 'id' is required".into()));
        }
        if self.steps.is_empty() {
            return Err(EngineError::Manifest(format!(
                "workflow '{}' must declare at least one step",
                self.id
            )));
        }

        let mut all: Vec<&Step> = Vec::new();
        for step in &self.steps {
            all.push(step);
            collect_nested(step, &mut all);
        }

        let mut ids: HashSet<&str> = HashSet::new();
        for step in &all {
            if !ids.insert(step.id.as_str()) {
                return Err(EngineError::Manifest(format!(
                    "duplicate step id '{}'",
                    step.id
                )));
            }
        }

        // Handoffs are a top-level control-flow boundary in v1; nesting one
        // inside a parallel/condition would make the pause/resume point unclear.
        for step in &self.steps {
            check_no_nested_handoff(step, false)?;
        }

        // Nested (parallel/condition-local) steps are inline and cannot declare
        // their own dependencies: their ordering is owned by the container.
        let top_ids: HashSet<&str> = self.steps.iter().map(|s| s.id.as_str()).collect();
        for step in &all {
            let is_top_level = top_ids.contains(step.id.as_str());
            if !is_top_level && !step.after.is_empty() {
                return Err(EngineError::Manifest(format!(
                    "step '{}' is nested inside a parallel/condition and cannot declare 'after'",
                    step.id
                )));
            }
        }

        // per-kind field validation + reference resolution
        let top_ids: HashSet<&str> = self.steps.iter().map(|s| s.id.as_str()).collect();
        for step in &self.steps {
            validate_step_fields(step, &top_ids)?;
            if step
                .spec
                .wait_for
                .as_ref()
                .map(|ids| !ids.is_empty())
                .unwrap_or(false)
            {
                return Err(EngineError::Manifest(format!(
                    "step '{}' uses wait_for/join, which is not supported in v1; use a parallel step",
                    step.id
                )));
            }
        }

        // A step id may be a condition branch target, but only in one branch of
        // one condition: re-entering a branch would make resume/skip semantics
        // ambiguous.
        let mut branch_owner: HashSet<&str> = HashSet::new();
        for step in &self.steps {
            if step.kind() == StepKind::Condition {
                for r in condition_refs(step) {
                    if let StepRef::Id(id) = r {
                        if !branch_owner.insert(id) {
                            return Err(EngineError::Manifest(format!(
                                "step '{id}' appears in more than one condition branch"
                            )));
                        }
                    }
                }
            }
        }

        execution_order(self)?;
        Ok(())
    }

    /// Check supplied inputs against the manifest's `inputs` declarations.
    pub fn validate_inputs(&self, inputs: &Value) -> Result<(), EngineError> {
        let obj = inputs
            .as_object()
            .ok_or_else(|| EngineError::Manifest("inputs must be a JSON object".into()))?;
        for (name, spec) in &self.inputs {
            match obj.get(name) {
                None if spec.required => {
                    return Err(EngineError::Manifest(format!(
                        "missing required input '{name}'"
                    )));
                }
                None => {}
                Some(value) if !type_matches(value, &spec.kind) => {
                    return Err(EngineError::Manifest(format!(
                        "input '{name}' must be of type {} (got {})",
                        spec.kind,
                        value_kind(value)
                    )));
                }
                Some(_) => {}
            }
        }
        Ok(())
    }

    pub fn step(&self, id: &str) -> Option<&Step> {
        self.steps.iter().find(|s| s.id == id)
    }
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn type_matches(value: &Value, kind: &str) -> bool {
    match kind {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => match value {
            Value::Number(n) => {
                n.as_i64().is_some()
                    || n.as_u64().is_some()
                    || n.as_f64().map(|f| f.fract() == 0.0).unwrap_or(false)
            }
            _ => false,
        },
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => false,
    }
}

// ---------------------------------------------------------------- inputs

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputSpec {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_true")]
    pub required: bool,
}

// ---------------------------------------------------------------- failure policy

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnFailure {
    #[default]
    Fail,
    Continue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnError {
    #[default]
    Fail,
    Retry,
    Skip,
}

// ---------------------------------------------------------------- retry

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryPolicy {
    /// Total attempts, including the first. Default 3 when a retry block exists.
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    /// Per-attempt delays in ms. Empty = exponential backoff from `base_backoff_ms`.
    #[serde(default)]
    pub backoff_ms: Vec<u64>,
    /// Which error classes may be retried. Defaults to the transient classes.
    #[serde(default)]
    pub retry_on: Vec<ErrorClass>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            backoff_ms: Vec::new(),
            retry_on: crate::error::RETRYABLE_CLASSES.to_vec(),
        }
    }
}

fn default_max_attempts() -> u32 {
    3
}

impl RetryPolicy {
    pub fn backoff_for(&self, attempt: u32) -> u64 {
        // `attempt` is the attempt that just failed (1-based).
        let idx = attempt.saturating_sub(1) as usize;
        if let Some(ms) = self.backoff_ms.get(idx) {
            return *ms;
        }
        if !self.backoff_ms.is_empty() {
            // Replicate the final configured delay rather than growing forever.
            return *self.backoff_ms.last().unwrap_or(&0);
        }
        500u64.saturating_mul(1u64 << attempt.saturating_sub(1).min(16))
    }
}

// ---------------------------------------------------------------- steps

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    #[serde(flatten)]
    pub common: StepCommon,
    #[serde(flatten)]
    pub spec: StepSpec,
}

impl std::ops::Deref for Step {
    type Target = StepCommon;

    fn deref(&self) -> &Self::Target {
        &self.common
    }
}

impl Step {
    pub fn kind(&self) -> StepKind {
        self.spec.kind
    }

    pub fn kind_name(&self) -> &'static str {
        match self.spec.kind {
            StepKind::ToolCall => "tool_call",
            StepKind::AgentRun => "agent_run",
            StepKind::Delay => "delay",
            StepKind::Condition => "condition",
            StepKind::Parallel => "parallel",
            StepKind::Handoff => "handoff",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepCommon {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    /// Per-step deadline in seconds. Omitted => engine default (300); 0 = no timeout.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub on_error: OnError,
    /// Optional JSON-schema-style descriptors for this step's outputs.
    #[serde(default)]
    pub outputs: BTreeMap<String, Value>,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub retry: Option<RetryPolicy>,
    #[serde(default)]
    pub requires_approval: Option<ApprovalRequirement>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepSpec {
    pub kind: StepKind,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub args: Option<Value>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub input: Option<Value>,
    #[serde(default)]
    pub duration_secs: Option<u64>,
    #[serde(default)]
    pub when: Option<String>,
    #[serde(default)]
    pub then: Option<Vec<StepRef>>,
    #[serde(rename = "else", default)]
    pub else_: Option<Vec<StepRef>>,
    #[serde(default)]
    pub steps: Option<Vec<Step>>,
    #[serde(default, rename = "wait_for")]
    pub wait_for: Option<Vec<String>>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default, rename = "resume_as")]
    pub resume_as: Option<ResumeAs>,
}

// ---------------------------------------------------------------- kinds

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    ToolCall,
    AgentRun,
    Delay,
    Condition,
    Parallel,
    Handoff,
}

/// A reference to a step: either a top-level step id or an inline step object
/// (allowed inside a condition's `then`/`else`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
#[allow(
    clippy::large_enum_variant,
    reason = "Step is the common inline payload; v1 workflows stay small"
)]
pub enum StepRef {
    Id(String),
    Inline(Step),
}

impl StepRef {
    pub fn inline(&self) -> Option<&Step> {
        match self {
            StepRef::Inline(step) => Some(step),
            StepRef::Id(_) => None,
        }
    }
}

/// `"user_input"` or the id of an agent to resume as.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ResumeAs {
    #[default]
    UserInput,
    Agent(String),
}

impl Serialize for ResumeAs {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ResumeAs::UserInput => serializer.serialize_str("user_input"),
            ResumeAs::Agent(agent) => serializer.serialize_str(agent),
        }
    }
}

impl<'de> Deserialize<'de> for ResumeAs {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if raw == "user_input" {
            Ok(ResumeAs::UserInput)
        } else {
            Ok(ResumeAs::Agent(raw))
        }
    }
}

impl ResumeAs {
    pub fn agent_id(&self) -> Option<&str> {
        match self {
            ResumeAs::UserInput => None,
            ResumeAs::Agent(agent) => Some(agent),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequirement {
    pub action: String,
    #[serde(default)]
    pub detail_template: Option<String>,
}

// ---------------------------------------------------------------- validation helpers

fn condition_refs(step: &Step) -> impl Iterator<Item = &StepRef> {
    step.spec
        .then
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .chain(step.spec.else_.as_deref().unwrap_or(&[]).iter())
}

fn collect_nested<'a>(step: &'a Step, out: &mut Vec<&'a Step>) {
    match step.kind() {
        StepKind::Condition => {
            for r in condition_refs(step) {
                if let StepRef::Inline(inner) = r {
                    out.push(inner);
                    collect_nested(inner, out);
                }
            }
        }
        StepKind::Parallel => {
            for child in step.spec.steps.iter().flatten() {
                out.push(child);
                collect_nested(child, out);
            }
        }
        _ => {}
    }
}

fn check_no_nested_handoff(step: &Step, nested: bool) -> Result<(), EngineError> {
    if nested && step.kind() == StepKind::Handoff {
        return Err(EngineError::Manifest(format!(
            "handoff step '{}' must be top-level (nested handoffs are not supported in v1)",
            step.id
        )));
    }
    match step.kind() {
        StepKind::Condition => {
            for r in condition_refs(step) {
                if let StepRef::Inline(inner) = r {
                    check_no_nested_handoff(inner, true)?;
                }
            }
        }
        StepKind::Parallel => {
            for child in step.spec.steps.iter().flatten() {
                check_no_nested_handoff(child, true)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_step_fields(step: &Step, top_ids: &HashSet<&str>) -> Result<(), EngineError> {
    let spec = &step.spec;
    let where_msg = || format!("step '{}'", step.id);
    let only = |allowed: &[&str]| -> Result<(), EngineError> {
        let present: Vec<&str> = [
            ("tool", spec.tool.is_some()),
            ("args", spec.args.is_some()),
            ("agent", spec.agent.is_some()),
            ("input", spec.input.is_some()),
            ("duration_secs", spec.duration_secs.is_some()),
            ("when", spec.when.is_some()),
            (
                "then",
                spec.then.as_ref().map(|v| !v.is_empty()).unwrap_or(false),
            ),
            (
                "else",
                spec.else_.as_ref().map(|v| !v.is_empty()).unwrap_or(false),
            ),
            (
                "steps",
                spec.steps.as_ref().map(|v| !v.is_empty()).unwrap_or(false),
            ),
            ("wait_for", spec.wait_for.is_some()),
            ("prompt", spec.prompt.is_some()),
            ("resume_as", spec.resume_as.is_some()),
        ]
        .into_iter()
        .filter(|(_, present)| *present)
        .map(|(name, _)| name)
        .collect();
        let stray: Vec<&str> = present
            .into_iter()
            .filter(|name| !allowed.contains(name))
            .collect();
        if stray.is_empty() {
            Ok(())
        } else {
            Err(EngineError::Manifest(format!(
                "{} of kind '{}' cannot use {}'",
                where_msg(),
                step.kind_name(),
                stray.join(", ")
            )))
        }
    };

    match step.kind() {
        StepKind::ToolCall => {
            only(&["tool", "args"])?;
            let tool = spec.tool.as_deref().ok_or_else(|| {
                EngineError::Manifest(format!("{} is missing 'tool'", where_msg()))
            })?;
            if tool.trim().is_empty() {
                return Err(EngineError::Manifest(format!(
                    "{} has an empty 'tool'",
                    where_msg()
                )));
            }
            match &spec.args {
                Some(Value::Object(_)) => {}
                Some(_) => {
                    return Err(EngineError::Manifest(format!(
                        "{} tool '{}' args must be a JSON object",
                        where_msg(),
                        tool
                    )));
                }
                None => {
                    return Err(EngineError::Manifest(format!(
                        "{} is missing 'args'",
                        where_msg()
                    )));
                }
            }
        }
        StepKind::AgentRun => {
            only(&["agent", "input"])?;
            let agent = spec.agent.as_deref().ok_or_else(|| {
                EngineError::Manifest(format!("{} is missing 'agent'", where_msg()))
            })?;
            if agent.trim().is_empty() {
                return Err(EngineError::Manifest(format!(
                    "{} has an empty 'agent'",
                    where_msg()
                )));
            }
            if spec.input.is_none() {
                return Err(EngineError::Manifest(format!(
                    "{} is missing 'input'",
                    where_msg()
                )));
            }
        }
        StepKind::Delay => {
            only(&["duration_secs"])?;
            if spec.duration_secs.is_none() {
                return Err(EngineError::Manifest(format!(
                    "{} is missing 'duration_secs'",
                    where_msg()
                )));
            }
        }
        StepKind::Condition => {
            only(&["when", "then", "else"])?;
            if spec
                .when
                .as_deref()
                .map(|w| w.trim().is_empty())
                .unwrap_or(true)
            {
                return Err(EngineError::Manifest(format!(
                    "{} has an empty 'when' expression",
                    where_msg()
                )));
            }
            let then_empty = spec.then.as_ref().map(|v| v.is_empty()).unwrap_or(true);
            let else_empty = spec.else_.as_ref().map(|v| v.is_empty()).unwrap_or(true);
            if then_empty && else_empty {
                return Err(EngineError::Manifest(format!(
                    "{} has empty then/else branches",
                    where_msg()
                )));
            }
            let then = spec.then.as_deref().unwrap_or(&[]);
            let else_ = spec.else_.as_deref().unwrap_or(&[]);
            for r in then.iter().chain(else_) {
                if let StepRef::Id(id) = r {
                    if !top_ids.contains(id.as_str()) {
                        return Err(EngineError::Manifest(format!(
                            "{} references unknown step '{id}' in then/else",
                            where_msg()
                        )));
                    }
                }
            }
        }
        StepKind::Parallel => {
            only(&["steps"])?;
            let children = spec
                .steps
                .as_ref()
                .ok_or_else(|| EngineError::Manifest(format!("{} has no 'steps'", where_msg())))?;
            if children.is_empty() {
                return Err(EngineError::Manifest(format!(
                    "{} has no parallel children",
                    where_msg()
                )));
            }
            for child in children {
                if !child.after.is_empty() {
                    return Err(EngineError::Manifest(format!(
                        "parallel child '{}' cannot declare 'after' (children run concurrently)",
                        child.id
                    )));
                }
                validate_step_fields(child, top_ids)?;
            }
        }
        StepKind::Handoff => {
            only(&["prompt", "resume_as"])?;
            if spec
                .prompt
                .as_deref()
                .map(|p| p.trim().is_empty())
                .unwrap_or(true)
            {
                return Err(EngineError::Manifest(format!(
                    "{} has an empty 'prompt'",
                    where_msg()
                )));
            }
        }
    }
    Ok(())
}

/// Stable topological order of top-level steps. Container steps (condition,
/// parallel) are nodes; branch targets get an edge from their container.
pub fn execution_order(manifest: &WorkflowManifest) -> Result<Vec<usize>, EngineError> {
    let n = manifest.steps.len();
    let mut deps: Vec<HashSet<usize>> = vec![HashSet::new(); n];

    // id -> owning top-level index (the step itself, or the nearest container)
    let mut owner: HashMap<String, usize> = HashMap::new();
    for (i, step) in manifest.steps.iter().enumerate() {
        owner.insert(step.id.clone(), i);
        match step.kind() {
            StepKind::Condition => {
                for r in condition_refs(step) {
                    if let StepRef::Inline(inner) = r {
                        owner.insert(inner.id.clone(), i);
                    }
                }
            }
            StepKind::Parallel => {
                for child in step.spec.steps.iter().flatten() {
                    owner.insert(child.id.clone(), i);
                }
            }
            _ => {}
        }
    }

    for (i, step) in manifest.steps.iter().enumerate() {
        for after in &step.after {
            let owner_idx = *owner.get(after).ok_or_else(|| {
                EngineError::Manifest(format!(
                    "step '{}' references unknown 'after' target '{after}'",
                    step.id
                ))
            })?;
            if owner_idx != i {
                deps[i].insert(owner_idx);
            }
        }
        if step.kind() == StepKind::Condition {
            for r in condition_refs(step) {
                if let StepRef::Id(id) = r {
                    if let Some(&target) = owner.get(id) {
                        if target != i {
                            // Branch targets run inside the condition, but the
                            // flat order still needs the edge so the loop skips
                            // them after the condition completed them.
                            deps[target].insert(i);
                        }
                    }
                }
            }
        }
    }

    // Kahn, smallest index first for determinism.
    let mut indegree: Vec<usize> = (0..n).map(|i| deps[i].len()).collect();
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, ds) in deps.iter().enumerate() {
        for &d in ds {
            dependents[d].push(i);
        }
    }
    let mut ready: Vec<usize> = (0..n).filter(|i| indegree[*i] == 0).collect();
    ready.sort_unstable();
    let mut order = Vec::with_capacity(n);
    while let Some(i) = ready.first().copied() {
        ready.remove(0);
        order.push(i);
        for &child in &dependents[i] {
            indegree[child] -= 1;
            if indegree[child] == 0 {
                ready.push(child);
                ready.sort_unstable();
            }
        }
    }
    if order.len() != n {
        let stuck: Vec<&str> = (0..n)
            .filter(|i| indegree[*i] > 0)
            .map(|i| manifest.steps[i].id.as_str())
            .collect();
        return Err(EngineError::Manifest(format!(
            "workflow step dependencies contain a cycle involving: {}",
            stuck.join(", ")
        )));
    }
    Ok(order)
}
