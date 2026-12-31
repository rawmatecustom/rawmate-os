//! Phase 4 — provider-independent enrichment gateway (domain logic).
//!
//! The gateway owns the contract agents see: stages, budget, idempotency,
//! cost/margin ledger, partial-vs-failed semantics, and a single redaction
//! boundary. Providers are swappable traits; the mock providers are fixtures,
//! not TREG/BlitzAPI/EXA and not a pricing benchmark.

use std::collections::HashMap;

use rawmate_config::redact_secrets;
use serde::{Deserialize, Serialize};

use crate::common::{parse_instant, resolve_visibility, DomainError, Visibility};

// ---------------------------------------------------------------- requests

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EnrichmentStage {
    Company,
    People,
    EmailFind,
    EmailVerify,
}

impl EnrichmentStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Company => "company",
            Self::People => "people",
            Self::EmailFind => "email_find",
            Self::EmailVerify => "email_verify",
        }
    }

    pub fn all() -> [Self; 4] {
        [
            Self::Company,
            Self::People,
            Self::EmailFind,
            Self::EmailVerify,
        ]
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnrichmentTarget {
    pub name: String,
    pub domain: Option<String>,
    pub linkedin_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnrichmentOptions {
    pub include_contacts: bool,
    pub share_contacts: bool,
    pub country: Option<String>,
}

impl Default for EnrichmentOptions {
    fn default() -> Self {
        Self {
            include_contacts: true,
            share_contacts: false,
            country: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnrichmentRequest {
    pub tenant: String,
    pub agent_id: String,
    pub target: EnrichmentTarget,
    pub stages: Vec<EnrichmentStage>,
    /// Maximum spend for this job (minor units/cents).
    pub budget_cents: i64,
    /// Amount charged to the tenant on success (minor units/cents).
    pub price_cents: i64,
    pub idempotency_key: String,
    pub options: EnrichmentOptions,
}

impl EnrichmentRequest {
    pub fn new(
        tenant: impl Into<String>,
        agent_id: impl Into<String>,
        target: EnrichmentTarget,
        stages: Vec<EnrichmentStage>,
        budget_cents: i64,
        price_cents: i64,
        idempotency_key: impl Into<String>,
    ) -> Self {
        Self {
            tenant: tenant.into(),
            agent_id: agent_id.into(),
            target,
            stages,
            budget_cents,
            price_cents,
            idempotency_key: idempotency_key.into(),
            options: EnrichmentOptions::default(),
        }
    }
}

// ---------------------------------------------------------------- providers

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProviderCapabilities {
    pub company: bool,
    pub people: bool,
    pub email_find: bool,
    pub email_verify: bool,
}

impl ProviderCapabilities {
    fn supports(self, stage: EnrichmentStage) -> bool {
        match stage {
            EnrichmentStage::Company => self.company,
            EnrichmentStage::People => self.people,
            EnrichmentStage::EmailFind => self.email_find,
            EnrichmentStage::EmailVerify => self.email_verify,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompanyProfile {
    pub name: String,
    pub domain: String,
    pub employee_count_band: Option<String>,
    pub country: Option<String>,
    pub inferred: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Contact {
    pub name: String,
    pub email: String,
    pub title: Option<String>,
    pub inferred: bool,
    pub verified: bool,
    pub visibility: Visibility,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProviderResult {
    pub company: Option<CompanyProfile>,
    pub contacts: Vec<Contact>,
    pub metadata: serde_json::Value,
    /// Actual provider charge in minor units (cents); 0 when free/failed.
    pub cost_cents: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderErrorKind {
    Transient,
    Quota,
    Auth,
    Permanent,
}

#[derive(Clone, Debug)]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    /// May contain provider payload/secret-shaped text; the gateway redacts
    /// before this reaches a job, ledger, or client.
    pub message: String,
}

pub struct ProviderCall {
    pub stage: EnrichmentStage,
    pub target: EnrichmentTarget,
    pub request_id: String,
}

pub trait EnrichmentProvider: Send + Sync {
    fn name(&self) -> &str;
    fn capabilities(&self) -> ProviderCapabilities;
    fn estimate(&self, _stage: EnrichmentStage) -> Option<i64> {
        None
    }
    fn lookup(&self, call: &ProviderCall) -> Result<ProviderResult, ProviderError>;
}

// ---------------------------------------------------------------- mock provider

struct MockProfile {
    company: CompanyProfile,
    contacts: Vec<Contact>,
}

/// Deterministic fixture provider. `transient_failures` and `quota_remaining`
/// let tests exercise retry/partial paths without live providers or randomness.
pub struct MockProvider {
    name: String,
    capabilities: ProviderCapabilities,
    catalog: HashMap<String, MockProfile>,
    costs_cents: HashMap<EnrichmentStage, i64>,
    transient_failures: HashMap<String, u32>,
    attempts: std::sync::Mutex<HashMap<String, u32>>,
    quota_remaining: std::sync::Mutex<i64>,
}

impl MockProvider {
    pub fn new() -> Self {
        let mut catalog = HashMap::new();
        catalog.insert(
            "acme.example".to_string(),
            MockProfile {
                company: CompanyProfile {
                    name: "Acme Example".to_string(),
                    domain: "acme.example".to_string(),
                    employee_count_band: Some("51-200".to_string()),
                    country: Some("US".to_string()),
                    inferred: false,
                },
                contacts: vec![
                    Contact {
                        name: "Ada Lovelace".to_string(),
                        email: "ada@acme.example".to_string(),
                        title: Some("Procurement".to_string()),
                        inferred: false,
                        verified: true,
                        visibility: Visibility::Private,
                    },
                    Contact {
                        name: "Grace Hopper".to_string(),
                        email: "grace@acme.example".to_string(),
                        title: Some("Engineering".to_string()),
                        inferred: true,
                        verified: false,
                        visibility: Visibility::Private,
                    },
                ],
            },
        );
        catalog.insert(
            "flaky.example".to_string(),
            MockProfile {
                company: CompanyProfile {
                    name: "Flaky Example".to_string(),
                    domain: "flaky.example".to_string(),
                    employee_count_band: None,
                    country: Some("US".to_string()),
                    inferred: false,
                },
                contacts: vec![Contact {
                    name: "Alan Turing".to_string(),
                    email: "alan@flaky.example".to_string(),
                    title: None,
                    inferred: false,
                    verified: false,
                    visibility: Visibility::Private,
                }],
            },
        );
        catalog.insert(
            "quota.example".to_string(),
            MockProfile {
                company: CompanyProfile {
                    name: "Quota Example".to_string(),
                    domain: "quota.example".to_string(),
                    employee_count_band: Some("11-50".to_string()),
                    country: None,
                    inferred: false,
                },
                contacts: vec![Contact {
                    name: "Katherine Johnson".to_string(),
                    email: "katherine@quota.example".to_string(),
                    title: Some("Finance".to_string()),
                    inferred: false,
                    verified: true,
                    visibility: Visibility::Private,
                }],
            },
        );
        catalog.insert(
            "empty.example".to_string(),
            MockProfile {
                company: CompanyProfile {
                    name: "Empty Example".to_string(),
                    domain: "empty.example".to_string(),
                    employee_count_band: None,
                    country: None,
                    inferred: false,
                },
                contacts: vec![],
            },
        );
        let mut costs_cents = HashMap::new();
        costs_cents.insert(EnrichmentStage::Company, 2);
        costs_cents.insert(EnrichmentStage::People, 3);
        costs_cents.insert(EnrichmentStage::EmailFind, 2);
        costs_cents.insert(EnrichmentStage::EmailVerify, 1);
        Self {
            name: "mock-fixture".to_string(),
            capabilities: ProviderCapabilities {
                company: true,
                people: true,
                email_find: true,
                email_verify: true,
            },
            catalog,
            costs_cents,
            transient_failures: HashMap::new(),
            attempts: std::sync::Mutex::new(HashMap::new()),
            quota_remaining: std::sync::Mutex::new(i64::MAX),
        }
    }

    pub fn with_transient_failures(
        mut self,
        domain: &str,
        stage: EnrichmentStage,
        failures: u32,
    ) -> Self {
        self.transient_failures
            .insert(format!("{}|{}", domain, stage.as_str()), failures);
        self
    }

    pub fn with_quota_remaining(mut self, calls: i64) -> Self {
        self.quota_remaining = std::sync::Mutex::new(calls);
        self
    }

    fn domain_key(target: &EnrichmentTarget) -> String {
        target
            .domain
            .clone()
            .unwrap_or_else(|| target.name.to_lowercase())
    }

    fn sanitize_metadata(metadata: &serde_json::Value) -> (serde_json::Value, usize) {
        fn walk(value: &serde_json::Value, redactions: &mut usize) -> serde_json::Value {
            match value {
                serde_json::Value::Object(map) => {
                    let mut out = serde_json::Map::new();
                    for (key, value) in map {
                        let lower = key.to_ascii_lowercase();
                        if lower.contains("key")
                            || lower.contains("token")
                            || lower.contains("secret")
                            || lower.contains("authorization")
                            || lower.contains("password")
                        {
                            *redactions += 1;
                            continue;
                        }
                        out.insert(key.clone(), walk(value, redactions));
                    }
                    serde_json::Value::Object(out)
                }
                serde_json::Value::String(text) => {
                    let redacted = redact_secrets(text);
                    if redacted != *text {
                        *redactions += 1;
                    }
                    serde_json::Value::String(redacted)
                }
                other => other.clone(),
            }
        }
        let mut redactions = 0;
        (walk(metadata, &mut redactions), redactions)
    }
}

impl Default for MockProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl EnrichmentProvider for MockProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities
    }

    fn estimate(&self, stage: EnrichmentStage) -> Option<i64> {
        self.costs_cents.get(&stage).copied()
    }

    fn lookup(&self, call: &ProviderCall) -> Result<ProviderResult, ProviderError> {
        let domain = Self::domain_key(&call.target);
        let quota = *self.quota_remaining.lock().expect("quota mutex");
        if quota == 0 {
            return Err(ProviderError {
                kind: ProviderErrorKind::Quota,
                message: "provider quota exhausted".to_string(),
            });
        }

        let attempt_key = format!("{}|{}", domain, call.stage.as_str());
        let failures = *self.transient_failures.get(&attempt_key).unwrap_or(&0);
        let attempts = {
            let mut map = self.attempts.lock().expect("attempts mutex");
            let counter = map.entry(attempt_key).or_insert(0);
            *counter += 1;
            *counter
        };
        if attempts <= failures {
            return Err(ProviderError {
                kind: ProviderErrorKind::Transient,
                message: "temporary provider timeout".to_string(),
            });
        }

        let Some(profile) = self.catalog.get(&domain) else {
            return Err(ProviderError {
                kind: ProviderErrorKind::Permanent,
                message: format!("no fixture profile for domain {domain}"),
            });
        };

        let contacts = if matches!(
            call.stage,
            EnrichmentStage::People | EnrichmentStage::EmailFind | EnrichmentStage::EmailVerify
        ) {
            let mut contacts = profile.contacts.clone();
            if call.stage == EnrichmentStage::EmailVerify {
                for contact in &mut contacts {
                    contact.verified = true;
                }
            }
            contacts
        } else {
            Vec::new()
        };

        let metadata = serde_json::json!({
            "provider": self.name,
            "stage": call.stage.as_str(),
            "api_key": "sk-liv...cret",
            "authorization": "Bearer fixture-token-value",
            "upstream_request_id": "fixture-request",
        });

        *self.quota_remaining.lock().expect("quota mutex") -= 1;

        Ok(ProviderResult {
            company: Some(profile.company.clone()),
            contacts,
            metadata,
            cost_cents: self.costs_cents.get(&call.stage).copied().unwrap_or(0),
        })
    }
}

// ---------------------------------------------------------------- job model

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum JobStatus {
    Queued,
    Running,
    Complete,
    Partial,
    Failed,
    Cancelled,
}

impl JobStatus {
    fn terminal(self) -> bool {
        matches!(
            self,
            Self::Complete | Self::Partial | Self::Failed | Self::Cancelled
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum StageStatus {
    Pending,
    Completed,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
pub struct StageState {
    pub stage: EnrichmentStage,
    pub status: StageStatus,
    pub provider: Option<String>,
    pub attempts: u32,
    pub actual_cents: i64,
    pub redactions_applied: usize,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct JobError {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct LedgerEntry {
    pub job_id: String,
    pub tenant: String,
    pub agent_id: String,
    pub stage: EnrichmentStage,
    pub provider: String,
    pub idempotency_key: String,
    pub attempt: u32,
    pub estimate_cents: i64,
    pub actual_cents: i64,
    pub replayed: bool,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct EnrichmentResult {
    pub job_id: String,
    pub company: Option<CompanyProfile>,
    pub contacts: Vec<Contact>,
    pub stages_completed: Vec<EnrichmentStage>,
    pub share_contacts: bool,
    pub redactions_applied: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct EnrichmentJob {
    pub id: String,
    pub request: EnrichmentRequest,
    pub status: JobStatus,
    pub stages: Vec<StageState>,
    pub estimate_cents: i64,
    pub actual_cents: i64,
    pub price_cents: i64,
    pub error: Option<JobError>,
    pub result: Option<EnrichmentResult>,
    pub stage_outputs: Vec<(EnrichmentStage, ProviderResult)>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct JobView {
    pub job: EnrichmentJob,
    pub replayed: bool,
}

// ---------------------------------------------------------------- gateway

#[derive(Clone, Debug)]
pub struct GatewayPolicy {
    pub default_job_budget_cents: i64,
    pub per_tenant_daily_cap_cents: i64,
    pub platform_overhead_cents: i64,
    pub max_attempts_per_stage: u32,
}

impl Default for GatewayPolicy {
    fn default() -> Self {
        Self {
            default_job_budget_cents: 500,
            per_tenant_daily_cap_cents: 1_000,
            platform_overhead_cents: 0,
            max_attempts_per_stage: 2,
        }
    }
}

pub struct EnrichmentGateway {
    providers: Vec<Box<dyn EnrichmentProvider>>,
    policy: GatewayPolicy,
    jobs: HashMap<String, EnrichmentJob>,
    idempotency_index: HashMap<String, String>,
    ledger: Vec<LedgerEntry>,
    tenant_spend_cents: HashMap<String, i64>,
    next_job_seq: u64,
}

impl EnrichmentGateway {
    pub fn new(providers: Vec<Box<dyn EnrichmentProvider>>, policy: GatewayPolicy) -> Self {
        Self {
            providers,
            policy,
            jobs: HashMap::new(),
            idempotency_index: HashMap::new(),
            ledger: Vec::new(),
            tenant_spend_cents: HashMap::new(),
            next_job_seq: 0,
        }
    }

    pub fn with_mock_provider() -> Self {
        Self::new(
            vec![Box::new(MockProvider::new())],
            GatewayPolicy::default(),
        )
    }

    pub fn ledger(&self) -> &[LedgerEntry] {
        &self.ledger
    }

    pub fn submit(&mut self, request: EnrichmentRequest, at: &str) -> Result<JobView, DomainError> {
        parse_instant(at)?;
        if request.tenant.trim().is_empty() || request.agent_id.trim().is_empty() {
            return Err(DomainError::Validation(
                "tenant and agent_id are required".to_string(),
            ));
        }
        if request.idempotency_key.trim().is_empty() {
            return Err(DomainError::Validation(
                "idempotency_key is required".to_string(),
            ));
        }
        if request.target.name.trim().is_empty() {
            return Err(DomainError::Validation(
                "target.name is required".to_string(),
            ));
        }
        if request.stages.is_empty() {
            return Err(DomainError::Validation(
                "at least one enrichment stage is required".to_string(),
            ));
        }
        if request
            .stages
            .iter()
            .any(|stage| request.stages.iter().filter(|s| *s == stage).count() > 1)
        {
            return Err(DomainError::Validation(
                "stages must not contain duplicates".to_string(),
            ));
        }
        if request.budget_cents <= 0 || request.price_cents <= 0 {
            return Err(DomainError::Validation(
                "budget_cents and price_cents must be positive".to_string(),
            ));
        }
        if request.price_cents > request.budget_cents {
            return Err(DomainError::Validation(
                "price_cents exceeds budget_cents".to_string(),
            ));
        }

        if let Some(job_id) = self.idempotency_index.get(&request.idempotency_key) {
            if let Some(existing) = self.jobs.get(job_id) {
                return Ok(JobView {
                    job: existing.clone(),
                    replayed: true,
                });
            }
        }

        let estimate_cents = self
            .providers
            .iter()
            .filter_map(|provider| {
                request
                    .stages
                    .iter()
                    .map(|stage| provider.estimate(*stage))
                    .collect::<Option<Vec<_>>>()
            })
            .flatten()
            .sum();

        let id = format!("enr_{:04}", self.next_job_seq);
        self.next_job_seq += 1;
        let stages = request.stages.clone();
        let idempotency_key = request.idempotency_key.clone();
        let job = EnrichmentJob {
            id: id.clone(),
            estimate_cents,
            actual_cents: 0,
            price_cents: request.price_cents,
            error: None,
            result: None,
            stage_outputs: Vec::new(),
            created_at: at.to_string(),
            updated_at: at.to_string(),
            request,
            status: JobStatus::Queued,
            stages: stages
                .iter()
                .map(|stage| StageState {
                    stage: *stage,
                    status: StageStatus::Pending,
                    provider: None,
                    attempts: 0,
                    actual_cents: 0,
                    redactions_applied: 0,
                    error: None,
                })
                .collect(),
        };
        self.jobs.insert(id.clone(), job.clone());
        self.idempotency_index.insert(idempotency_key, id);
        Ok(JobView {
            job,
            replayed: false,
        })
    }

    /// Run the next pending stage(s) until the job completes, partially
    /// fails, or the budget/quota stops it. Synchronous by design: no timers,
    /// no network, no background workers.
    pub fn advance(&mut self, job_id: &str, at: &str) -> Result<JobView, DomainError> {
        parse_instant(at)?;
        let mut job = self
            .jobs
            .get(job_id)
            .cloned()
            .ok_or_else(|| DomainError::NotFound(format!("job {job_id}")))?;
        if job.status.terminal() {
            return Ok(JobView {
                job,
                replayed: false,
            });
        }
        job.status = JobStatus::Running;
        job.updated_at = at.to_string();

        let mut failure: Option<JobError> = None;

        for stage in job.request.stages.clone() {
            let index = match job
                .stages
                .iter()
                .position(|item| item.stage == stage && item.status == StageStatus::Pending)
            {
                Some(index) => index,
                None => continue,
            };

            let remaining = job.request.budget_cents - job.actual_cents;
            let tenant_spend = self
                .tenant_spend_cents
                .get(&job.request.tenant)
                .copied()
                .unwrap_or(0);
            let tenant_remaining = self.policy.per_tenant_daily_cap_cents - tenant_spend;
            let effective_remaining = remaining.min(tenant_remaining);
            if effective_remaining <= 0 {
                failure = Some(JobError {
                    code: "budget_exceeded".to_string(),
                    message: if tenant_remaining <= 0 {
                        "per-tenant daily cap reached before the next stage".to_string()
                    } else {
                        "job budget exhausted before the next stage".to_string()
                    },
                });
                break;
            }

            let provider_index = match self
                .providers
                .iter()
                .position(|provider| provider.capabilities().supports(stage))
            {
                Some(index) => index,
                None => {
                    failure = Some(JobError {
                        code: "provider_unavailable".to_string(),
                        message: format!("no provider supports stage {}", stage.as_str()),
                    });
                    job.stages[index].status = StageStatus::Failed;
                    job.stages[index].error = failure.as_ref().map(|e| e.message.clone());
                    break;
                }
            };
            let provider_name = self.providers[provider_index].name().to_string();
            let estimate = self.providers[provider_index].estimate(stage).unwrap_or(0);
            if estimate > effective_remaining {
                failure = Some(JobError {
                    code: "budget_exceeded".to_string(),
                    message: if tenant_remaining <= effective_remaining {
                        format!(
                            "per-tenant daily cap would be exceeded by stage {} (estimate {} cents)",
                            stage.as_str(),
                            estimate
                        )
                    } else {
                        format!(
                            "stage {} estimate {} exceeds remaining budget {}",
                            stage.as_str(),
                            estimate,
                            effective_remaining
                        )
                    },
                });
                job.stages[index].status = StageStatus::Failed;
                job.stages[index].error = Some(failure.as_ref().unwrap().message.clone());
                break;
            }

            let mut attempts = 0_u32;
            let mut successful: Option<ProviderResult> = None;
            let mut last_error: Option<ProviderError> = None;
            loop {
                attempts += 1;
                let call = ProviderCall {
                    stage,
                    target: job.request.target.clone(),
                    request_id: format!("{}:{}:{}", job.id, stage.as_str(), attempts),
                };
                match self.providers[provider_index].lookup(&call) {
                    Ok(result) => {
                        successful = Some(result);
                        break;
                    }
                    Err(error) => {
                        let transient = error.kind == ProviderErrorKind::Transient;
                        self.ledger.push(LedgerEntry {
                            job_id: job.id.clone(),
                            tenant: job.request.tenant.clone(),
                            agent_id: job.request.agent_id.clone(),
                            stage,
                            provider: provider_name.to_string(),
                            idempotency_key: job.request.idempotency_key.clone(),
                            attempt: attempts,
                            estimate_cents: estimate,
                            actual_cents: 0,
                            replayed: false,
                            status: "failed_retry".to_string(),
                            error: Some(redact_secrets(&error.message)),
                        });
                        last_error = Some(error);
                        if !transient || attempts >= self.policy.max_attempts_per_stage {
                            break;
                        }
                    }
                }
            }

            match successful {
                Some(result) => {
                    let (metadata, redactions) = MockProvider::sanitize_metadata(&result.metadata);
                    let mut result = result;
                    result.metadata = metadata;
                    job.stage_outputs.push((stage, result.clone()));
                    job.actual_cents = job
                        .actual_cents
                        .checked_add(result.cost_cents)
                        .ok_or_else(|| DomainError::Validation("cost overflow".to_string()))?;
                    let tenant = self
                        .tenant_spend_cents
                        .entry(job.request.tenant.clone())
                        .or_insert(0);
                    *tenant = tenant.checked_add(result.cost_cents).ok_or_else(|| {
                        DomainError::Validation("tenant spend overflow".to_string())
                    })?;
                    job.stages[index].status = StageStatus::Completed;
                    job.stages[index].provider = Some(provider_name.clone());
                    job.stages[index].attempts = attempts;
                    job.stages[index].actual_cents = result.cost_cents;
                    job.stages[index].redactions_applied = redactions;
                    job.stages[index].error = None;
                    self.ledger.push(LedgerEntry {
                        job_id: job.id.clone(),
                        tenant: job.request.tenant.clone(),
                        agent_id: job.request.agent_id.clone(),
                        stage,
                        provider: provider_name.clone(),
                        idempotency_key: job.request.idempotency_key.clone(),
                        attempt: attempts,
                        estimate_cents: estimate,
                        actual_cents: result.cost_cents,
                        replayed: false,
                        status: "charged".to_string(),
                        error: None,
                    });
                    // Advance one stage per call; advance_all loops until terminal.
                    break;
                }
                None => {
                    let error = last_error.unwrap_or(ProviderError {
                        kind: ProviderErrorKind::Permanent,
                        message: "stage failed".to_string(),
                    });
                    let code = match error.kind {
                        ProviderErrorKind::Quota => "quota_exceeded",
                        ProviderErrorKind::Auth => "provider_error",
                        ProviderErrorKind::Permanent => "provider_error",
                        ProviderErrorKind::Transient => "provider_error",
                    };
                    failure = Some(JobError {
                        code: code.to_string(),
                        message: redact_secrets(&error.message),
                    });
                    job.stages[index].status = StageStatus::Failed;
                    job.stages[index].provider = Some(provider_name.clone());
                    job.stages[index].attempts = attempts;
                    job.stages[index].actual_cents = 0;
                    job.stages[index].error = Some(failure.as_ref().unwrap().message.clone());
                    break;
                }
            }
        }

        if failure.is_none()
            && job
                .stages
                .iter()
                .all(|item| item.status == StageStatus::Completed)
        {
            job.status = JobStatus::Complete;
            job.result = Some(build_result(&job, job.request.options.share_contacts));
        } else if failure.is_some() {
            job.status = if job.actual_cents > 0
                || job
                    .stages
                    .iter()
                    .any(|item| item.status == StageStatus::Completed)
            {
                JobStatus::Partial
            } else {
                JobStatus::Failed
            };
            job.error = failure;
        }
        job.updated_at = at.to_string();

        if (job.status == JobStatus::Complete || job.status == JobStatus::Partial)
            && job.result.is_none()
        {
            job.result = Some(build_result(&job, job.request.options.share_contacts));
        }

        self.jobs.insert(job_id.to_string(), job.clone());
        Ok(JobView {
            job,
            replayed: false,
        })
    }

    pub fn cancel(&mut self, job_id: &str, at: &str) -> Result<JobView, DomainError> {
        parse_instant(at)?;
        let job = self
            .jobs
            .get(job_id)
            .ok_or_else(|| DomainError::NotFound(format!("job {job_id}")))?;
        if job.status.terminal() {
            return Ok(JobView {
                job: job.clone(),
                replayed: false,
            });
        }
        let mut cancelled = job.clone();
        cancelled.status = JobStatus::Cancelled;
        cancelled.updated_at = at.to_string();
        cancelled.error = Some(JobError {
            code: "cancelled".to_string(),
            message: "job cancelled by requester".to_string(),
        });
        if cancelled.actual_cents > 0 || cancelled.result.is_some() {
            cancelled.result = Some(build_result(
                &cancelled,
                cancelled.request.options.share_contacts,
            ));
        }
        self.jobs.insert(job_id.to_string(), cancelled.clone());
        Ok(JobView {
            job: cancelled,
            replayed: false,
        })
    }

    pub fn result(&self, job_id: &str) -> Result<EnrichmentResult, DomainError> {
        let job = self
            .jobs
            .get(job_id)
            .ok_or_else(|| DomainError::NotFound(format!("job {job_id}")))?;
        match job.status {
            JobStatus::Complete | JobStatus::Partial | JobStatus::Cancelled => job
                .result
                .clone()
                .ok_or_else(|| DomainError::NotFound(format!("job {job_id} has no result"))),
            JobStatus::Failed => Err(DomainError::Validation(format!(
                "job {job_id} failed: {}",
                job.error
                    .as_ref()
                    .map(|e| e.message.as_str())
                    .unwrap_or("unknown")
            ))),
            JobStatus::Queued | JobStatus::Running => Err(DomainError::Validation(
                "job has not produced a result yet".to_string(),
            )),
        }
    }

    pub fn job(&self, job_id: &str) -> Option<&EnrichmentJob> {
        self.jobs.get(job_id)
    }

    pub fn ledger_for(&self, job_id: &str) -> Vec<LedgerEntry> {
        self.ledger
            .iter()
            .filter(|entry| entry.job_id == job_id)
            .cloned()
            .collect()
    }

    pub fn margin_cents(&self, job_id: &str) -> Result<i64, DomainError> {
        let job = self
            .jobs
            .get(job_id)
            .ok_or_else(|| DomainError::NotFound(format!("job {job_id}")))?;
        let overhead = self.policy.platform_overhead_cents;
        job.price_cents
            .checked_sub(job.actual_cents)
            .and_then(|gross| gross.checked_sub(overhead))
            .ok_or_else(|| DomainError::Validation("margin overflow".to_string()))
    }
}

fn build_result(job: &EnrichmentJob, share_contacts: bool) -> EnrichmentResult {
    let mut company = None;
    let mut contacts: Vec<Contact> = Vec::new();
    let mut stages_completed = Vec::new();

    for (stage, output) in &job.stage_outputs {
        stages_completed.push(*stage);
        if *stage == EnrichmentStage::Company {
            company = output.company.clone();
        }
        if matches!(
            stage,
            EnrichmentStage::People | EnrichmentStage::EmailFind | EnrichmentStage::EmailVerify
        ) {
            for contact in output.contacts.clone() {
                if let Some(existing) = contacts
                    .iter_mut()
                    .find(|existing| existing.email.eq_ignore_ascii_case(&contact.email))
                {
                    if contact.verified {
                        existing.verified = true;
                    }
                    if contact.inferred {
                        existing.inferred = true;
                    }
                } else {
                    contacts.push(contact);
                }
            }
        }
    }

    let requested = if share_contacts {
        Visibility::Shared
    } else {
        Visibility::Private
    };
    let redactions = job
        .stages
        .iter()
        .map(|stage| stage.redactions_applied)
        .sum::<usize>();
    for contact in &mut contacts {
        if let Ok(visibility) = resolve_visibility(requested, contact.inferred, true) {
            contact.visibility = visibility;
        } else {
            contact.visibility = Visibility::Private;
        }
    }

    EnrichmentResult {
        job_id: job.id.clone(),
        company,
        contacts,
        stages_completed,
        share_contacts,
        redactions_applied: redactions,
    }
}

/// Tenant spend cap is enforced before a stage starts; a job that would cross
/// the cap is stopped with `budget_exceeded` and no additional charge.
pub fn within_cap(spend_cents: i64, cap_cents: i64) -> bool {
    spend_cents < cap_cents
}
// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn request(
        domain: &str,
        key: &str,
        stages: Vec<EnrichmentStage>,
        budget: i64,
        price: i64,
    ) -> EnrichmentRequest {
        EnrichmentRequest::new(
            "tenant-acme",
            "agent-buyer",
            EnrichmentTarget {
                name: "Acme".to_string(),
                domain: Some(domain.to_string()),
                linkedin_url: None,
            },
            stages,
            budget,
            price,
            key,
        )
    }

    fn all() -> Vec<EnrichmentStage> {
        EnrichmentStage::all().to_vec()
    }

    fn advance_all(gateway: &mut EnrichmentGateway, job_id: &str) -> JobView {
        let mut view = gateway.advance(job_id, "2026-01-15T10:00:00Z").unwrap();
        while !view.job.status.terminal() {
            view = gateway.advance(job_id, "2026-01-15T10:01:00Z").unwrap();
        }
        view
    }

    fn ledger_sum(entries: &[LedgerEntry]) -> i64 {
        entries.iter().map(|entry| entry.actual_cents).sum()
    }

    #[test]
    fn complete_job_charges_once_and_reports_margin() {
        let mut gateway = EnrichmentGateway::with_mock_provider();
        let submitted = gateway
            .submit(
                request("acme.example", "key-complete", all(), 100, 100),
                "2026-01-15T10:00:00Z",
            )
            .unwrap();
        assert_eq!(submitted.job.status, JobStatus::Queued);
        assert_eq!(submitted.job.estimate_cents, 8);

        let view = advance_all(&mut gateway, &submitted.job.id);
        assert_eq!(view.job.status, JobStatus::Complete);
        assert_eq!(view.job.actual_cents, 8);
        assert_eq!(view.job.stages.len(), 4);
        assert!(view
            .job
            .stages
            .iter()
            .all(|stage| stage.status == StageStatus::Completed));

        let entries = gateway.ledger_for(&submitted.job.id);
        assert_eq!(entries.len(), 4);
        assert_eq!(ledger_sum(&entries), 8);
        assert!(entries.iter().all(|entry| entry.status == "charged"));
        assert_eq!(gateway.margin_cents(&submitted.job.id).unwrap(), 92);

        let result = gateway.result(&submitted.job.id).unwrap();
        assert_eq!(result.stages_completed.len(), 4);
        assert_eq!(result.company.as_ref().unwrap().domain, "acme.example");
        assert_eq!(result.contacts.len(), 2);
        assert!(result.contacts.iter().any(|contact| contact.verified));
        assert!(result.contacts.iter().any(|contact| contact.inferred));
    }

    #[test]
    fn idempotent_replay_adds_no_charge() {
        let mut gateway = EnrichmentGateway::with_mock_provider();
        let request = request("acme.example", "key-replay", all(), 100, 100);
        let first = gateway
            .submit(request.clone(), "2026-01-15T10:00:00Z")
            .unwrap();
        advance_all(&mut gateway, &first.job.id);
        let ledger_len = gateway.ledger().len();

        let replay = gateway.submit(request, "2026-01-15T10:02:00Z").unwrap();
        assert!(replay.replayed);
        assert_eq!(replay.job.id, first.job.id);
        assert_eq!(gateway.ledger().len(), ledger_len);
        assert_eq!(gateway.ledger_for(&first.job.id).len(), 4);

        let again = gateway
            .advance(&first.job.id, "2026-01-15T10:03:00Z")
            .unwrap();
        assert_eq!(again.job.status, JobStatus::Complete);
        assert_eq!(gateway.ledger().len(), ledger_len);
    }

    #[test]
    fn transient_verification_failure_retries_then_charges_once() {
        let provider = MockProvider::new().with_transient_failures(
            "flaky.example",
            EnrichmentStage::EmailVerify,
            1,
        );
        let mut gateway =
            EnrichmentGateway::new(vec![Box::new(provider)], GatewayPolicy::default());
        let submitted = gateway
            .submit(
                request("flaky.example", "key-flaky", all(), 100, 100),
                "2026-01-15T10:00:00Z",
            )
            .unwrap();

        let view = advance_all(&mut gateway, &submitted.job.id);
        assert_eq!(view.job.status, JobStatus::Complete);
        let verify = view
            .job
            .stages
            .iter()
            .find(|stage| stage.stage == EnrichmentStage::EmailVerify)
            .unwrap();
        assert_eq!(verify.attempts, 2);
        assert_eq!(verify.status, StageStatus::Completed);

        let entries = gateway.ledger_for(&submitted.job.id);
        let verify_entries: Vec<_> = entries
            .iter()
            .filter(|entry| entry.stage == EnrichmentStage::EmailVerify)
            .collect();
        assert_eq!(verify_entries.len(), 2);
        assert_eq!(verify_entries[0].status, "failed_retry");
        assert_eq!(verify_entries[0].actual_cents, 0);
        assert_eq!(verify_entries[1].status, "charged");
        assert_eq!(verify_entries[1].actual_cents, 1);
        // Only the successful attempt is charged; the retry does not double-charge.
        assert_eq!(ledger_sum(&entries), 8);
        assert_eq!(gateway.margin_cents(&submitted.job.id).unwrap(), 92);
    }

    #[test]
    fn quota_after_prior_work_yields_partial_with_spend() {
        let provider = MockProvider::new().with_quota_remaining(2);
        let mut gateway =
            EnrichmentGateway::new(vec![Box::new(provider)], GatewayPolicy::default());
        let submitted = gateway
            .submit(
                request("quota.example", "key-quota", all(), 100, 100),
                "2026-01-15T10:00:00Z",
            )
            .unwrap();

        let view = advance_all(&mut gateway, &submitted.job.id);
        assert_eq!(view.job.status, JobStatus::Partial);
        assert_eq!(view.job.actual_cents, 5);
        assert_eq!(view.job.error.as_ref().unwrap().code, "quota_exceeded");
        assert_eq!(view.job.stages[0].status, StageStatus::Completed);
        assert_eq!(view.job.stages[1].status, StageStatus::Completed);
        assert_eq!(view.job.stages[2].status, StageStatus::Failed);
        assert_eq!(view.job.stages[3].status, StageStatus::Pending);

        let entries = gateway.ledger_for(&submitted.job.id);
        assert_eq!(ledger_sum(&entries), 5);
        let result = gateway.result(&submitted.job.id).unwrap();
        assert_eq!(result.stages_completed.len(), 2);
        assert_eq!(result.contacts.len(), 1);
    }

    #[test]
    fn budget_exceeded_stops_before_spend() {
        let mut gateway = EnrichmentGateway::with_mock_provider();
        let submitted = gateway
            .submit(
                request("acme.example", "key-budget", all(), 3, 3),
                "2026-01-15T10:00:00Z",
            )
            .unwrap();

        let view = advance_all(&mut gateway, &submitted.job.id);
        assert_eq!(view.job.status, JobStatus::Partial);
        assert_eq!(view.job.actual_cents, 2);
        assert_eq!(view.job.error.as_ref().unwrap().code, "budget_exceeded");
        assert_eq!(view.job.stages[0].status, StageStatus::Completed);
        assert_eq!(view.job.stages[1].status, StageStatus::Failed);
        assert_eq!(gateway.ledger_for(&submitted.job.id).len(), 1);
        assert_eq!(ledger_sum(&gateway.ledger_for(&submitted.job.id)), 2);
    }

    #[test]
    fn tenant_daily_cap_blocks_later_jobs() {
        let policy = GatewayPolicy {
            per_tenant_daily_cap_cents: 4,
            ..GatewayPolicy::default()
        };
        let mut gateway = EnrichmentGateway::new(vec![Box::new(MockProvider::new())], policy);

        let first = gateway
            .submit(
                request(
                    "acme.example",
                    "cap-1",
                    vec![EnrichmentStage::Company],
                    100,
                    100,
                ),
                "2026-01-15T10:00:00Z",
            )
            .unwrap();
        advance_all(&mut gateway, &first.job.id);
        assert_eq!(first.job.id, "enr_0000");

        let second = gateway
            .submit(
                request(
                    "acme.example",
                    "cap-2",
                    vec![EnrichmentStage::Company],
                    100,
                    100,
                ),
                "2026-01-15T10:01:00Z",
            )
            .unwrap();
        advance_all(&mut gateway, &second.job.id);
        assert_eq!(
            gateway.ledger().iter().map(|e| e.actual_cents).sum::<i64>(),
            4
        );

        let third = gateway
            .submit(
                request(
                    "acme.example",
                    "cap-3",
                    vec![EnrichmentStage::Company],
                    100,
                    100,
                ),
                "2026-01-15T10:02:00Z",
            )
            .unwrap();
        let view = advance_all(&mut gateway, &third.job.id);
        assert_eq!(view.job.status, JobStatus::Failed);
        assert_eq!(view.job.actual_cents, 0);
        assert_eq!(view.job.error.as_ref().unwrap().code, "budget_exceeded");
        assert!(view.job.error.as_ref().unwrap().message.contains("cap"));
        assert_eq!(
            gateway.ledger().iter().map(|e| e.actual_cents).sum::<i64>(),
            4
        );
    }

    #[test]
    fn secrets_are_redacted_in_result_ledger_and_errors() {
        let mut gateway = EnrichmentGateway::with_mock_provider();
        let submitted = gateway
            .submit(
                request("acme.example", "key-secrets", all(), 100, 100),
                "2026-01-15T10:00:00Z",
            )
            .unwrap();
        let view = advance_all(&mut gateway, &submitted.job.id);
        assert_eq!(view.job.status, JobStatus::Complete);

        let result_json =
            serde_json::to_string(&gateway.result(&submitted.job.id).unwrap()).unwrap();
        let ledger_json = serde_json::to_string(gateway.ledger()).unwrap();
        assert!(!result_json.contains("sk-live-fixture-secret"));
        assert!(!result_json.contains("fixture-token-value"));
        assert!(!ledger_json.contains("sk-live-fixture-secret"));
        assert!(!ledger_json.contains("fixture-token-value"));
        assert!(
            gateway
                .result(&submitted.job.id)
                .unwrap()
                .redactions_applied
                > 0
        );

        struct SecretErrorProvider;
        impl EnrichmentProvider for SecretErrorProvider {
            fn name(&self) -> &str {
                "secret-error"
            }
            fn capabilities(&self) -> ProviderCapabilities {
                ProviderCapabilities {
                    company: true,
                    people: false,
                    email_find: false,
                    email_verify: false,
                }
            }
            fn estimate(&self, _stage: EnrichmentStage) -> Option<i64> {
                Some(1)
            }
            fn lookup(&self, _call: &ProviderCall) -> Result<ProviderResult, ProviderError> {
                Err(ProviderError {
                    kind: ProviderErrorKind::Permanent,
                    message: "upstream failed with sk-live-error-secret".to_string(),
                })
            }
        }

        let mut error_gateway = EnrichmentGateway::new(
            vec![Box::new(SecretErrorProvider)],
            GatewayPolicy::default(),
        );
        let failed = error_gateway
            .submit(
                request(
                    "acme.example",
                    "key-secret-error",
                    vec![EnrichmentStage::Company],
                    100,
                    100,
                ),
                "2026-01-15T10:00:00Z",
            )
            .unwrap();
        let view = advance_all(&mut error_gateway, &failed.job.id);
        assert_eq!(view.job.status, JobStatus::Failed);
        assert!(!view
            .job
            .error
            .as_ref()
            .unwrap()
            .message
            .contains("sk-live-error-secret"));
        assert!(serde_json::to_string(&error_gateway.ledger())
            .unwrap()
            .contains("[REDACTED]"));
    }

    #[test]
    fn inferred_contacts_never_public() {
        assert!(matches!(
            resolve_visibility(Visibility::Public, true, false),
            Err(DomainError::InferredNotPublic)
        ));
        assert!(matches!(
            resolve_visibility(Visibility::Public, false, true),
            Err(DomainError::ContactVisibilityCap)
        ));
        assert_eq!(
            resolve_visibility(Visibility::Public, false, false).unwrap(),
            Visibility::Public
        );

        let mut gateway = EnrichmentGateway::with_mock_provider();
        let mut req = request("acme.example", "key-vis", all(), 100, 100);
        req.options.share_contacts = true;
        let submitted = gateway.submit(req, "2026-01-15T10:00:00Z").unwrap();
        advance_all(&mut gateway, &submitted.job.id);
        let result = gateway.result(&submitted.job.id).unwrap();
        assert!(result
            .contacts
            .iter()
            .all(|contact| contact.visibility != Visibility::Public));
        assert!(result
            .contacts
            .iter()
            .any(|contact| contact.inferred && contact.visibility == Visibility::Shared));
    }

    #[test]
    fn invalid_requests_are_rejected_without_jobs() {
        let mut gateway = EnrichmentGateway::with_mock_provider();
        assert!(gateway
            .submit(
                request("acme.example", "k1", vec![], 100, 100),
                "2026-01-15T10:00:00Z",
            )
            .unwrap_err()
            .to_string()
            .contains("at least one"));
        assert!(gateway
            .submit(
                request(
                    "acme.example",
                    "k2",
                    vec![EnrichmentStage::Company, EnrichmentStage::Company],
                    100,
                    100,
                ),
                "2026-01-15T10:00:00Z",
            )
            .unwrap_err()
            .to_string()
            .contains("duplicates"));
        assert!(gateway
            .submit(
                request("acme.example", "k3", all(), 0, 0),
                "2026-01-15T10:00:00Z",
            )
            .unwrap_err()
            .to_string()
            .contains("positive"));
        assert!(gateway
            .submit(
                request("acme.example", "k4", all(), 5, 10),
                "2026-01-15T10:00:00Z",
            )
            .unwrap_err()
            .to_string()
            .contains("exceeds budget"));
        assert!(gateway.jobs.is_empty());
    }

    #[test]
    fn unknown_domain_fails_without_charge() {
        let mut gateway = EnrichmentGateway::with_mock_provider();
        let submitted = gateway
            .submit(
                request(
                    "unknown.example",
                    "key-unknown",
                    vec![EnrichmentStage::Company],
                    100,
                    100,
                ),
                "2026-01-15T10:00:00Z",
            )
            .unwrap();
        let view = advance_all(&mut gateway, &submitted.job.id);
        assert_eq!(view.job.status, JobStatus::Failed);
        assert_eq!(view.job.actual_cents, 0);
        assert_eq!(view.job.error.as_ref().unwrap().code, "provider_error");
        assert_eq!(ledger_sum(&gateway.ledger_for(&submitted.job.id)), 0);
    }

    #[test]
    fn cancel_queued_has_no_spend_and_cancel_running_keeps_completed_work() {
        let mut gateway = EnrichmentGateway::with_mock_provider();
        let queued = gateway
            .submit(
                request("acme.example", "key-cancel-q", all(), 100, 100),
                "2026-01-15T10:00:00Z",
            )
            .unwrap();
        let cancelled = gateway
            .cancel(&queued.job.id, "2026-01-15T10:01:00Z")
            .unwrap();
        assert_eq!(cancelled.job.status, JobStatus::Cancelled);
        assert_eq!(cancelled.job.actual_cents, 0);

        let running = gateway
            .submit(
                request("acme.example", "key-cancel-r", all(), 100, 100),
                "2026-01-15T10:02:00Z",
            )
            .unwrap();
        let partial = gateway
            .advance(&running.job.id, "2026-01-15T10:03:00Z")
            .unwrap();
        assert_eq!(partial.job.status, JobStatus::Running);
        let cancelled = gateway
            .cancel(&running.job.id, "2026-01-15T10:04:00Z")
            .unwrap();
        assert_eq!(cancelled.job.status, JobStatus::Cancelled);
        assert_eq!(cancelled.job.actual_cents, 2);
        assert!(cancelled.job.result.is_some());
        assert_eq!(cancelled.job.result.unwrap().stages_completed.len(), 1);
    }

    #[test]
    fn margin_can_be_negative_and_is_reported() {
        let mut gateway = EnrichmentGateway::with_mock_provider();
        let submitted = gateway
            .submit(
                request("acme.example", "key-margin", all(), 100, 5),
                "2026-01-15T10:00:00Z",
            )
            .unwrap();
        let view = advance_all(&mut gateway, &submitted.job.id);
        assert_eq!(view.job.status, JobStatus::Complete);
        assert_eq!(gateway.margin_cents(&submitted.job.id).unwrap(), -3);
    }
}
