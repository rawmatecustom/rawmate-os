//! Shared domain primitives: money, actors/roles, visibility, approvals,
//! transitions, and validation.
//!
//! Nothing here knows about the CLI, the runtime, or a database. Every phase
//! (4/8/9/10) is built from these pieces so money, approval binding, and
//! transition idempotency behave the same way across domains.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

pub const METHODOLOGY_VERSION: &str = "rawmate-domain-0.1.0";

// ---------------------------------------------------------------- money

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Money {
    /// Integer minor units (cents for USD/EUR); never a floating-point value.
    pub minor_units: i64,
    pub currency: String,
}

impl Money {
    pub fn new(minor_units: i64, currency: &str) -> Result<Self, DomainError> {
        Ok(Self {
            minor_units,
            currency: normalize_currency(currency)?,
        })
    }

    pub fn usd(minor_units: i64) -> Self {
        Self {
            minor_units,
            currency: "USD".to_string(),
        }
    }

    pub fn zero(currency: &str) -> Result<Self, DomainError> {
        Self::new(0, currency)
    }

    pub fn checked_add(self, other: Money) -> Result<Self, DomainError> {
        self.checked_same_currency(&other)?;
        Ok(Money {
            minor_units: self
                .minor_units
                .checked_add(other.minor_units)
                .ok_or_else(|| DomainError::Validation("money overflow".to_string()))?,
            currency: self.currency,
        })
    }

    pub fn checked_sub(self, other: Money) -> Result<Self, DomainError> {
        self.checked_same_currency(&other)?;
        Ok(Money {
            minor_units: self
                .minor_units
                .checked_sub(other.minor_units)
                .ok_or_else(|| DomainError::Validation("money overflow".to_string()))?,
            currency: self.currency,
        })
    }

    fn checked_same_currency(&self, other: &Money) -> Result<(), DomainError> {
        if self.currency != other.currency {
            return Err(DomainError::Validation(format!(
                "currency mismatch: {} vs {}",
                self.currency, other.currency
            )));
        }
        Ok(())
    }

    pub fn is_negative(self) -> bool {
        self.minor_units < 0
    }
}

pub fn normalize_currency(currency: &str) -> Result<String, DomainError> {
    let trimmed = currency.trim();
    if trimmed.len() != 3 || !trimmed.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(DomainError::Validation(format!(
            "invalid ISO 4217 currency code: {currency:?}"
        )));
    }
    Ok(trimmed.to_ascii_uppercase())
}

/// `quantity * unit_price_minor`, rejecting negative quantities/prices and overflow.
pub fn extended_minor(quantity: i64, unit_price_minor: i64) -> Result<i64, DomainError> {
    if quantity < 0 {
        return Err(DomainError::Validation(
            "quantity must be non-negative".to_string(),
        ));
    }
    if unit_price_minor < 0 {
        return Err(DomainError::Validation(
            "unit price must be non-negative".to_string(),
        ));
    }
    quantity
        .checked_mul(unit_price_minor)
        .ok_or_else(|| DomainError::Validation("line amount overflow".to_string()))
}

pub fn sum_extended(lines: &[(i64, i64)], currency: &str) -> Result<Money, DomainError> {
    let mut total = 0_i64;
    for (quantity, unit_price) in lines {
        total = total
            .checked_add(extended_minor(*quantity, *unit_price)?)
            .ok_or_else(|| DomainError::Validation("subtotal overflow".to_string()))?;
    }
    Money::new(total, currency)
}

/// Subtotal + freight + tax - discount, all in minor units, one currency.
/// `discount_minor` is a positive amount that is subtracted.
pub fn order_totals(
    lines: &[(i64, i64)],
    freight_minor: i64,
    tax_minor: i64,
    discount_minor: i64,
    currency: &str,
) -> Result<Money, DomainError> {
    if freight_minor < 0 || tax_minor < 0 || discount_minor < 0 {
        return Err(DomainError::Validation(
            "freight/tax/discount must be non-negative".to_string(),
        ));
    }
    let mut total = sum_extended(lines, currency)?.minor_units;
    total = total
        .checked_add(freight_minor)
        .and_then(|v| v.checked_add(tax_minor))
        .ok_or_else(|| DomainError::Validation("total overflow".to_string()))?;
    if discount_minor > total {
        return Err(DomainError::Validation(
            "discount exceeds subtotal plus freight/tax".to_string(),
        ));
    }
    total = total
        .checked_sub(discount_minor)
        .ok_or_else(|| DomainError::Validation("total underflow".to_string()))?;
    Money::new(total, currency)
}

// ---------------------------------------------------------------- actors

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    Buyer,
    ProcurementManager,
    Finance,
    Operations,
    QA,
    Approver,
    Supplier,
    Admin,
}

impl Role {
    pub fn is_supplier_side(self) -> bool {
        matches!(self, Role::Supplier)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActorKind {
    Human,
    Agent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Actor {
    pub id: String,
    pub role: Role,
    pub kind: ActorKind,
}

impl Actor {
    pub fn human(id: impl Into<String>, role: Role) -> Self {
        Self {
            id: id.into(),
            role,
            kind: ActorKind::Human,
        }
    }

    pub fn agent(id: impl Into<String>, role: Role) -> Self {
        Self {
            id: id.into(),
            role,
            kind: ActorKind::Agent,
        }
    }

    pub fn is_agent(&self) -> bool {
        self.kind == ActorKind::Agent
    }
}

// ---------------------------------------------------------------- visibility

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Visibility {
    Private,
    Shared,
    Public,
}

/// Visibility is not authorization: this only enforces the publication caps.
/// Inferred facts are never public, and contacts cap at `shared` unless a
/// separate consent/license control says otherwise (this domain does not grant it).
pub fn resolve_visibility(
    requested: Visibility,
    inferred: bool,
    is_contact: bool,
) -> Result<Visibility, DomainError> {
    match requested {
        Visibility::Public if inferred => Err(DomainError::InferredNotPublic),
        Visibility::Public if is_contact => Err(DomainError::ContactVisibilityCap),
        other => Ok(other),
    }
}

// ---------------------------------------------------------------- errors

#[derive(Debug, thiserror::Error)]
pub enum DomainError {
    #[error("invalid transition on {entity} from {from} to {to}: {reason}")]
    InvalidTransition {
        entity: String,
        from: String,
        to: String,
        reason: String,
    },
    #[error("approval required: {0}")]
    ApprovalRequired(String),
    #[error("approval denied: {0}")]
    ApprovalDenied(String),
    #[error("approval expired: {0}")]
    ApprovalExpired(String),
    #[error("approval does not cover the requested action/scope: {0}")]
    ApprovalMismatch(String),
    #[error("guard failed: {0}")]
    GuardFailed(String),
    #[error("validation failed: {0}")]
    Validation(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("not authorized: {0}")]
    NotAuthorized(String),
    #[error("inferred data cannot be public")]
    InferredNotPublic,
    #[error("contact visibility is capped at shared")]
    ContactVisibilityCap,
    #[error("insufficient data: {0}")]
    InsufficientData(String),
}

impl DomainError {
    /// Stable machine class used by tools/CLI output.
    pub fn code(&self) -> &'static str {
        match self {
            DomainError::InvalidTransition { .. } => "invalid_transition",
            DomainError::ApprovalRequired(_) => "approval_required",
            DomainError::ApprovalDenied(_) => "approval_denied",
            DomainError::ApprovalExpired(_) => "approval_expired",
            DomainError::ApprovalMismatch(_) => "approval_mismatch",
            DomainError::GuardFailed(_) => "guard_failed",
            DomainError::Validation(_) => "validation",
            DomainError::NotFound(_) => "not_found",
            DomainError::Conflict(_) => "conflict",
            DomainError::NotAuthorized(_) => "not_authorized",
            DomainError::InferredNotPublic => "inferred_not_public",
            DomainError::ContactVisibilityCap => "contact_visibility_cap",
            DomainError::InsufficientData(_) => "insufficient_data",
        }
    }
}

// ---------------------------------------------------------------- validation helpers

pub fn require_non_empty(value: &str, field: &str) -> Result<(), DomainError> {
    if value.trim().is_empty() {
        return Err(DomainError::Validation(format!(
            "{field} must not be empty"
        )));
    }
    Ok(())
}

pub fn require_non_negative(value: i64, field: &str) -> Result<(), DomainError> {
    if value < 0 {
        return Err(DomainError::Validation(format!(
            "{field} must be non-negative"
        )));
    }
    Ok(())
}

pub fn parse_date(value: &str) -> Result<NaiveDate, DomainError> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| {
        DomainError::Validation(format!("invalid date (expected YYYY-MM-DD): {value}"))
    })
}

pub fn require_date_range(start: &str, end: &str) -> Result<(), DomainError> {
    let start = parse_date(start)?;
    let end = parse_date(end)?;
    if end < start {
        return Err(DomainError::Validation(
            "period end precedes period start".to_string(),
        ));
    }
    Ok(())
}

pub fn parse_instant(value: &str) -> Result<DateTime<Utc>, DomainError> {
    DateTime::parse_from_rfc3339(value)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|_| DomainError::Validation(format!("invalid RFC3339 timestamp: {value}")))
}

// ---------------------------------------------------------------- approvals

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Action {
    ReleaseRequirement,
    PublishRfq,
    NegotiateRound,
    NegotiateOutsideMandate,
    AcceptQuotation,
    AwardSupplier,
    CreatePoHandoff,
    SampleFee,
    PoSubmission,
    PoAmendment,
    ProductionRelease,
    ShipmentDispatch,
    AcceptVariance,
    WriteOff,
    SupplierSuspension,
}

impl Action {
    /// Every commercial action in these phases is a buyer-side commitment.
    /// A supplier-side actor may not approve one.
    pub fn is_buyer_commitment(self) -> bool {
        true
    }
}

impl std::fmt::Display for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Denied,
    Expired,
    Voided,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Approval {
    pub id: String,
    pub action: Action,
    pub entity_type: String,
    pub entity_id: String,
    pub revision: u32,
    pub amount: Option<Money>,
    pub requester_id: String,
    pub approver_id: String,
    pub status: ApprovalStatus,
    pub rationale: String,
    pub evidence_refs: Vec<String>,
    pub created_at: String,
    pub decided_at: Option<String>,
    pub expires_at: String,
    pub decision_note: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NewApproval {
    pub id: String,
    pub action: Action,
    pub entity_type: String,
    pub entity_id: String,
    pub revision: u32,
    pub amount: Option<Money>,
    pub requester: Actor,
    pub approver: Actor,
    pub rationale: String,
    pub evidence_refs: Vec<String>,
    pub created_at: String,
    pub expires_at: String,
}

#[derive(Clone, Debug)]
pub struct ApprovalRegistry {
    approvals: Vec<Approval>,
}

impl Default for ApprovalRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ApprovalRegistry {
    pub fn new() -> Self {
        Self {
            approvals: Vec::new(),
        }
    }

    pub fn approvals(&self) -> &[Approval] {
        &self.approvals
    }

    pub fn get(&self, id: &str) -> Option<&Approval> {
        self.approvals.iter().find(|approval| approval.id == id)
    }

    /// Request an approval. Self-approval and supplier-side approval of a
    /// buyer commitment are hard errors; pending approvals authorize nothing.
    pub fn request(&mut self, req: NewApproval) -> Result<Approval, DomainError> {
        if req.requester.id == req.approver.id {
            return Err(DomainError::NotAuthorized(
                "requester cannot approve their own request".to_string(),
            ));
        }
        if req.approver.role.is_supplier_side() && req.action.is_buyer_commitment() {
            return Err(DomainError::NotAuthorized(
                "supplier-side actor cannot approve a buyer commitment".to_string(),
            ));
        }
        if parse_instant(&req.expires_at)? <= parse_instant(&req.created_at)? {
            return Err(DomainError::Validation(
                "approval expiry must be after creation".to_string(),
            ));
        }
        if self.approvals.iter().any(|approval| approval.id == req.id) {
            return Err(DomainError::Conflict(format!(
                "approval id already exists: {}",
                req.id
            )));
        }
        let approval = Approval {
            id: req.id,
            action: req.action,
            entity_type: req.entity_type,
            entity_id: req.entity_id,
            revision: req.revision,
            amount: req.amount,
            requester_id: req.requester.id,
            approver_id: req.approver.id,
            status: ApprovalStatus::Pending,
            rationale: req.rationale,
            evidence_refs: req.evidence_refs,
            created_at: req.created_at,
            decided_at: None,
            expires_at: req.expires_at,
            decision_note: None,
        };
        self.approvals.push(approval.clone());
        Ok(approval)
    }

    /// Decide a pending approval. Decisions are immutable once recorded.
    pub fn decide(
        &mut self,
        id: &str,
        approver_id: &str,
        approved: bool,
        note: Option<&str>,
        at: &str,
    ) -> Result<Approval, DomainError> {
        let approval = self
            .approvals
            .iter_mut()
            .find(|approval| approval.id == id)
            .ok_or_else(|| DomainError::NotFound(format!("approval {id}")))?;
        if approval.status != ApprovalStatus::Pending {
            return Err(DomainError::Conflict(format!(
                "approval {id} is already {:?}",
                approval.status
            )));
        }
        if approval.approver_id != approver_id {
            return Err(DomainError::NotAuthorized(format!(
                "approver {approver_id} is not the named approver for {id}"
            )));
        }
        if parse_instant(at)? > parse_instant(&approval.expires_at)? {
            return Err(DomainError::ApprovalExpired(id.to_string()));
        }
        approval.status = if approved {
            ApprovalStatus::Approved
        } else {
            ApprovalStatus::Denied
        };
        approval.decided_at = Some(at.to_string());
        approval.decision_note = note.map(str::to_string);
        Ok(approval.clone())
    }

    /// Check that an approval is approved, unexpired, and bound to this exact
    /// action/entity/revision/amount. Pending and denied values never pass.
    pub fn require(
        &self,
        approval_id: Option<&str>,
        action: Action,
        entity_id: &str,
        revision: u32,
        amount: Option<Money>,
        at: &str,
    ) -> Result<Approval, DomainError> {
        let id = approval_id.ok_or_else(|| {
            DomainError::ApprovalRequired(format!(
                "{action} on {entity_id} revision {revision} requires an approval id"
            ))
        })?;
        let approval = self
            .approvals
            .iter()
            .find(|approval| approval.id == id)
            .ok_or_else(|| DomainError::ApprovalMismatch(format!("unknown approval {id}")))?;
        match approval.status {
            ApprovalStatus::Pending => Err(DomainError::ApprovalRequired(format!(
                "approval {id} is still pending"
            ))),
            ApprovalStatus::Denied => Err(DomainError::ApprovalDenied(id.to_string())),
            ApprovalStatus::Voided | ApprovalStatus::Expired => {
                Err(DomainError::ApprovalExpired(id.to_string()))
            }
            ApprovalStatus::Approved => {
                if parse_instant(at)? > parse_instant(&approval.expires_at)? {
                    return Err(DomainError::ApprovalExpired(id.to_string()));
                }
                if approval.action != action
                    || approval.entity_id != entity_id
                    || approval.revision != revision
                    || approval.amount != amount
                {
                    return Err(DomainError::ApprovalMismatch(format!(
                        "approval {id} is bound to {} {} rev {} amount {:?}, not {} {} rev {} amount {:?}",
                        approval.action, approval.entity_id, approval.revision, approval.amount,
                        action, entity_id, revision, amount
                    )));
                }
                Ok(approval.clone())
            }
        }
    }

    /// Void every live approval bound to an entity revision (amendments).
    pub fn void_entity(&mut self, entity_id: &str, revision: u32) {
        for approval in &mut self.approvals {
            if approval.entity_id == entity_id
                && approval.revision == revision
                && matches!(
                    approval.status,
                    ApprovalStatus::Pending | ApprovalStatus::Approved
                )
            {
                approval.status = ApprovalStatus::Voided;
            }
        }
    }
}

// ---------------------------------------------------------------- transitions

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TransitionRecord {
    pub idempotency_key: String,
    pub from: String,
    pub to: String,
    pub actor_id: String,
    pub approval_id: Option<String>,
    pub at: String,
}

#[derive(Clone, Debug)]
pub struct TransitionCmd {
    pub idempotency_key: String,
    pub actor: Actor,
    pub approval_id: Option<String>,
    pub at: String,
}

impl TransitionCmd {
    pub fn new(idempotency_key: impl Into<String>, actor: Actor, at: impl Into<String>) -> Self {
        Self {
            idempotency_key: idempotency_key.into(),
            actor,
            approval_id: None,
            at: at.into(),
        }
    }

    pub fn with_approval(mut self, approval_id: Option<String>) -> Self {
        self.approval_id = approval_id;
        self
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DomainEvent {
    pub event_id: String,
    pub event_type: String,
    pub entity_type: String,
    pub entity_id: String,
    pub revision: u32,
    pub from: String,
    pub to: String,
    pub actor_id: String,
    pub approval_id: Option<String>,
    pub idempotency_key: String,
    pub at: String,
    pub payload: serde_json::Value,
}

pub trait Entity: Clone {
    fn entity_type(&self) -> &'static str;
    fn event_namespace(&self) -> &'static str {
        self.entity_type()
    }
    fn id(&self) -> &str;
    fn state(&self) -> &str;
    fn revision(&self) -> u32;
    fn history(&self) -> &[TransitionRecord];
    fn set_state(&mut self, state: &str);
    fn push_history(&mut self, record: TransitionRecord);
}

fn fnv1a(input: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn event_id(cmd: &TransitionCmd, entity_type: &str, entity_id: &str, target: &str) -> String {
    let raw = format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
        cmd.idempotency_key, entity_type, entity_id, target, cmd.actor.id
    );
    format!("evt_{:016x}", fnv1a(&raw))
}

/// Apply a state transition after the guard passes. The event is built only
/// after the new state and history are committed, so an event never claims a
/// state that was not persisted. Replaying the same idempotency key in the
/// target state is a no-op; a key used for a different transition conflicts.
pub fn transition<T: Entity>(
    entity: &mut T,
    cmd: &TransitionCmd,
    target: &str,
    allowed: &[(&str, &str)],
    guard: impl FnOnce(&T) -> Result<(), DomainError>,
) -> Result<Option<DomainEvent>, DomainError> {
    let from = entity.state().to_string();
    let entity_type = entity.entity_type();
    let namespace = entity.event_namespace();
    if from == target {
        let replayed = entity.history().last().is_some_and(|record| {
            record.idempotency_key == cmd.idempotency_key && record.to == target
        });
        if replayed {
            return Ok(None);
        }
        return Err(DomainError::InvalidTransition {
            entity: entity_type.to_string(),
            from: from.clone(),
            to: target.to_string(),
            reason: "entity is already in this state".to_string(),
        });
    }
    if !allowed.contains(&(from.as_str(), target)) {
        return Err(DomainError::InvalidTransition {
            entity: entity_type.to_string(),
            from: from.clone(),
            to: target.to_string(),
            reason: "transition is not allowed".to_string(),
        });
    }
    if let Some(record) = entity
        .history()
        .iter()
        .find(|record| record.idempotency_key == cmd.idempotency_key)
    {
        return Err(DomainError::Conflict(format!(
            "idempotency key {} was already used for {} -> {}",
            record.idempotency_key, record.from, record.to
        )));
    }

    guard(entity)?;

    entity.set_state(target);
    entity.push_history(TransitionRecord {
        idempotency_key: cmd.idempotency_key.clone(),
        from: from.clone(),
        to: target.to_string(),
        actor_id: cmd.actor.id.clone(),
        approval_id: cmd.approval_id.clone(),
        at: cmd.at.clone(),
    });

    let payload = serde_json::json!({
        "from": from,
        "to": target,
        "actor_id": cmd.actor.id,
        "actor_role": format!("{:?}", cmd.actor.role).to_lowercase(),
        "approval_id": cmd.approval_id,
    });

    Ok(Some(DomainEvent {
        event_id: event_id(cmd, entity_type, entity.id(), target),
        event_type: format!("{}.{}", namespace, target),
        entity_type: entity_type.to_string(),
        entity_id: entity.id().to_string(),
        revision: entity.revision(),
        from,
        to: target.to_string(),
        actor_id: cmd.actor.id.clone(),
        approval_id: cmd.approval_id.clone(),
        idempotency_key: cmd.idempotency_key.clone(),
        at: cmd.at.clone(),
        payload,
    }))
}

// ---------------------------------------------------------------- small shared helpers

pub fn require_positive_integer(value: u64, field: &str) -> Result<(), DomainError> {
    if value == 0 {
        return Err(DomainError::Validation(format!("{field} must be positive")));
    }
    Ok(())
}
