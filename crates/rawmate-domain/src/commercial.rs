//! Phase 8 — commercial domain logic (requirement → RFQ → quotation →
//! negotiation → award).
//!
//! Pure and deterministic: no clocks, I/O, network, timers, or persistence.
//! Time is always an explicit RFC3339/date argument so a scenario can be
//! replayed byte-for-byte. Money is integer minor units; totals reconcile to
//! lines plus freight/tax/discount (discount subtracted), never floats.
//!
//! The module is domain logic only. It is not a production service, does not
//! persist state, and does not claim production readiness.

use std::collections::{HashMap, HashSet};

use crate::common::{
    extended_minor, normalize_currency, order_totals, parse_date, parse_instant,
    resolve_visibility, sum_extended, transition, Action, Actor, Approval, ApprovalRegistry,
    DomainError, DomainEvent, Entity, Money, NewApproval, TransitionCmd, Visibility,
};

use chrono::Duration;

// ---------------------------------------------------------------- errors

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommercialError {
    UnknownQuoteLine {
        line_id: String,
    },
    MissingQuoteLine {
        line_id: String,
    },
    DuplicateLineId {
        line_id: String,
    },
    QuantityMismatch {
        line_id: String,
        rfq: i64,
        quote: i64,
    },
    UomMismatch {
        line_id: String,
        rfq: String,
        quote: String,
    },
    CurrencyMismatch {
        expected: String,
        actual: String,
    },
    QuoteLineAboveReference {
        line_id: String,
        reference: i64,
        quoted: i64,
    },
    TotalsOverflow(String),
    DiscountExceedsTotal(String),
    InvalidLineInput(String),
    OutsideMandate {
        total: i64,
        floor: i64,
        ceiling: i64,
    },
    OutsideMandateTerms {
        incoterm: String,
        lead_time_days: i32,
        max_lead_time_days: i32,
    },
    InvalidMandate {
        floor: i64,
        ceiling: i64,
    },
    InvalidTransition {
        entity: String,
        from: String,
        to: String,
        reason: String,
    },
    IdempotencyConflict(String),
    ApprovalRequired(String),
    ApprovalDenied(String),
    ApprovalExpired(String),
    ApprovalMismatch(String),
    NotAuthorized(String),
    NotFound(String),
    Conflict(String),
    GuardFailed(String),
    Validation(String),
    QuoteNotAccepted {
        quotation_id: String,
        status: String,
    },
    QuoteExpired {
        quotation_id: String,
        valid_until: String,
        at: String,
    },
    AwardAmountMismatch {
        award: i64,
        quotation: i64,
    },
    AwardSupplierMismatch {
        award: String,
        quotation: String,
    },
    AwardQuotationMismatch {
        award: String,
        quotation: String,
    },
    AwardRfqMismatch {
        award: String,
        quotation: String,
    },
    AwardCurrencyMismatch {
        award: String,
        quotation: String,
    },
    AwardOverCeiling {
        amount: i64,
        ceiling: i64,
    },
    AwardBelowFloor {
        amount: i64,
        floor: i64,
    },
    SharedRequiresCounterpartyScope,
    InferredNotPublic,
    ContactVisibilityCap,
}

impl CommercialError {
    /// Stable machine class for logs/CLI output.
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownQuoteLine { .. } => "unknown_quote_line",
            Self::MissingQuoteLine { .. } => "missing_quote_line",
            Self::DuplicateLineId { .. } => "duplicate_line_id",
            Self::QuantityMismatch { .. } => "quantity_mismatch",
            Self::UomMismatch { .. } => "uom_mismatch",
            Self::CurrencyMismatch { .. } => "currency_mismatch",
            Self::QuoteLineAboveReference { .. } => "quote_line_above_reference",
            Self::TotalsOverflow(_) | Self::DiscountExceedsTotal(_) => "totals_overflow",
            Self::InvalidLineInput(_) => "invalid_line_input",
            Self::OutsideMandate { .. } => "outside_mandate",
            Self::OutsideMandateTerms { .. } => "outside_mandate_terms",
            Self::InvalidMandate { .. } => "invalid_mandate",
            Self::InvalidTransition { .. } => "invalid_transition",
            Self::IdempotencyConflict(_) => "idempotency_conflict",
            Self::ApprovalRequired(_) => "approval_required",
            Self::ApprovalDenied(_) => "approval_denied",
            Self::ApprovalExpired(_) => "approval_expired",
            Self::ApprovalMismatch(_) => "approval_mismatch",
            Self::NotAuthorized(_) => "not_authorized",
            Self::NotFound(_) => "not_found",
            Self::Conflict(_) => "conflict",
            Self::GuardFailed(_) => "guard_failed",
            Self::Validation(_) => "validation",
            Self::QuoteNotAccepted { .. } => "quote_not_accepted",
            Self::QuoteExpired { .. } => "quote_expired",
            Self::AwardAmountMismatch { .. } => "award_amount_mismatch",
            Self::AwardSupplierMismatch { .. } => "award_supplier_mismatch",
            Self::AwardQuotationMismatch { .. } => "award_quotation_mismatch",
            Self::AwardRfqMismatch { .. } => "award_rfq_mismatch",
            Self::AwardCurrencyMismatch { .. } => "award_currency_mismatch",
            Self::AwardOverCeiling { .. } => "award_over_ceiling",
            Self::AwardBelowFloor { .. } => "award_below_floor",
            Self::SharedRequiresCounterpartyScope => "shared_requires_counterparty_scope",
            Self::InferredNotPublic => "inferred_not_public",
            Self::ContactVisibilityCap => "contact_visibility_cap",
        }
    }
}

impl std::fmt::Display for CommercialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownQuoteLine { line_id } => {
                write!(f, "quote references unknown RFQ line {line_id}")
            }
            Self::MissingQuoteLine { line_id } => {
                write!(f, "RFQ line {line_id} was not quoted")
            }
            Self::DuplicateLineId { line_id } => write!(f, "duplicate line id {line_id}"),
            Self::QuantityMismatch {
                line_id,
                rfq,
                quote,
            } => write!(f, "line {line_id} quantity {quote} != RFQ quantity {rfq}"),
            Self::UomMismatch {
                line_id,
                rfq,
                quote,
            } => write!(f, "line {line_id} UOM {quote} != RFQ UOM {rfq}"),
            Self::CurrencyMismatch { expected, actual } => write!(
                f,
                "currency mismatch: expected {expected}, got {actual}"
            ),
            Self::QuoteLineAboveReference {
                line_id,
                reference,
                quoted,
            } => write!(
                f,
                "line {line_id} price {quoted} exceeds RFQ reference {reference}"
            ),
            Self::TotalsOverflow(detail) => write!(f, "totals overflow: {detail}"),
            Self::DiscountExceedsTotal(detail) => write!(f, "discount exceeds total: {detail}"),
            Self::InvalidLineInput(detail) => write!(f, "invalid line input: {detail}"),
            Self::OutsideMandate {
                total,
                floor,
                ceiling,
            } => write!(f, "mandate exceeded: total {total} outside [{floor}, {ceiling}]"),
            Self::OutsideMandateTerms {
                incoterm,
                lead_time_days,
                max_lead_time_days,
            } => write!(
                f,
                "mandate terms exceeded: {incoterm} with {lead_time_days}d exceeds max {max_lead_time_days}d"
            ),
            Self::InvalidMandate { floor, ceiling } => {
                write!(f, "invalid mandate: floor {floor} > ceiling {ceiling}")
            }
            Self::InvalidTransition {
                entity,
                from,
                to,
                reason,
            } => write!(f, "invalid {entity} transition {from} -> {to}: {reason}"),
            Self::IdempotencyConflict(detail) => write!(f, "idempotency conflict: {detail}"),
            Self::ApprovalRequired(detail) => write!(f, "approval required: {detail}"),
            Self::ApprovalDenied(detail) => write!(f, "approval denied: {detail}"),
            Self::ApprovalExpired(detail) => write!(f, "approval expired: {detail}"),
            Self::ApprovalMismatch(detail) => write!(f, "approval mismatch: {detail}"),
            Self::NotAuthorized(detail) => write!(f, "not authorized: {detail}"),
            Self::NotFound(detail) => write!(f, "not found: {detail}"),
            Self::Conflict(detail) => write!(f, "conflict: {detail}"),
            Self::GuardFailed(detail) => write!(f, "guard failed: {detail}"),
            Self::Validation(detail) => write!(f, "validation failed: {detail}"),
            Self::QuoteNotAccepted {
                quotation_id,
                status,
            } => write!(f, "quotation {quotation_id} is {status}, not accepted"),
            Self::QuoteExpired {
                quotation_id,
                valid_until,
                at,
            } => write!(
                f,
                "quotation {quotation_id} expired on {valid_until} (attempt at {at})"
            ),
            Self::AwardAmountMismatch { award, quotation } => write!(
                f,
                "award amount {award} != accepted quotation total {quotation}"
            ),
            Self::AwardSupplierMismatch { award, quotation } => write!(
                f,
                "award supplier {award} != quotation supplier {quotation}"
            ),
            Self::AwardQuotationMismatch { award, quotation } => write!(
                f,
                "award quotation {award} != selected quotation {quotation}"
            ),
            Self::AwardRfqMismatch { award, quotation } => write!(
                f,
                "award RFQ {award} != quotation RFQ {quotation}"
            ),
            Self::AwardCurrencyMismatch { award, quotation } => write!(
                f,
                "award currency {award} != quotation currency {quotation}"
            ),
            Self::AwardOverCeiling { amount, ceiling } => {
                write!(f, "award amount {amount} exceeds ceiling {ceiling}")
            }
            Self::AwardBelowFloor { amount, floor } => {
                write!(f, "award amount {amount} is below floor {floor}")
            }
            Self::SharedRequiresCounterpartyScope => {
                write!(f, "shared visibility requires an explicit counterparty scope")
            }
            Self::InferredNotPublic => write!(f, "inferred data cannot be public"),
            Self::ContactVisibilityCap => write!(f, "contact visibility is capped at shared"),
        }
    }
}

impl From<DomainError> for CommercialError {
    fn from(err: DomainError) -> Self {
        match err {
            DomainError::InvalidTransition {
                entity,
                from,
                to,
                reason,
            } => Self::InvalidTransition {
                entity,
                from,
                to,
                reason,
            },
            DomainError::ApprovalRequired(message) => Self::ApprovalRequired(message),
            DomainError::ApprovalDenied(message) => Self::ApprovalDenied(message),
            DomainError::ApprovalExpired(message) => Self::ApprovalExpired(message),
            DomainError::ApprovalMismatch(message) => Self::ApprovalMismatch(message),
            DomainError::GuardFailed(message) => Self::GuardFailed(message),
            DomainError::Validation(message) => Self::Validation(message),
            DomainError::NotFound(message) => Self::NotFound(message),
            DomainError::Conflict(message) => Self::Conflict(message),
            DomainError::NotAuthorized(message) => Self::NotAuthorized(message),
            DomainError::InferredNotPublic => Self::InferredNotPublic,
            DomainError::ContactVisibilityCap => Self::ContactVisibilityCap,
            DomainError::InsufficientData(message) => Self::Validation(message),
        }
    }
}

fn domain_validation(err: DomainError) -> CommercialError {
    match err {
        DomainError::Validation(message)
            if message.contains("overflow") || message.contains("underflow") =>
        {
            CommercialError::TotalsOverflow(message)
        }
        DomainError::Validation(message) if message.contains("discount exceeds") => {
            CommercialError::DiscountExceedsTotal(message)
        }
        other => CommercialError::from(other),
    }
}

fn invalid_transition(
    entity: &str,
    from: &str,
    to: &str,
    reason: impl Into<String>,
) -> CommercialError {
    CommercialError::InvalidTransition {
        entity: entity.to_string(),
        from: from.to_string(),
        to: to.to_string(),
        reason: reason.into(),
    }
}

fn apply_transition<T: Entity>(
    entity: &mut T,
    cmd: &TransitionCmd,
    target: &str,
    allowed: &[(&str, &str)],
) -> Result<Option<DomainEvent>, CommercialError> {
    transition(entity, cmd, target, allowed, |_| Ok(())).map_err(CommercialError::from)
}

// ---------------------------------------------------------------- core entity

#[derive(Clone, Debug)]
pub struct EntityCore {
    entity_type: &'static str,
    id: String,
    state: String,
    /// Document/record revision bound to approvals. Transitions advance the
    /// state, not the revision; amendments create a new record/revision.
    revision: u32,
    history: Vec<crate::common::TransitionRecord>,
}

impl EntityCore {
    fn new(entity_type: &'static str, id: impl Into<String>, state: &str, revision: u32) -> Self {
        Self {
            entity_type,
            id: id.into(),
            state: state.to_string(),
            revision,
            history: Vec::new(),
        }
    }

    fn state(&self) -> &str {
        &self.state
    }
}

macro_rules! delegate_entity {
    ($ty:ty, $core:ident) => {
        impl Entity for $ty {
            fn entity_type(&self) -> &'static str {
                self.$core.entity_type()
            }

            fn id(&self) -> &str {
                self.$core.id()
            }

            fn state(&self) -> &str {
                self.$core.state()
            }

            fn revision(&self) -> u32 {
                self.$core.revision()
            }

            fn history(&self) -> &[crate::common::TransitionRecord] {
                self.$core.history()
            }

            fn set_state(&mut self, state: &str) {
                self.$core.set_state(state);
            }

            fn push_history(&mut self, record: crate::common::TransitionRecord) {
                self.$core.push_history(record);
            }
        }
    };
}

impl Entity for EntityCore {
    fn entity_type(&self) -> &'static str {
        self.entity_type
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn state(&self) -> &str {
        &self.state
    }

    fn revision(&self) -> u32 {
        self.revision
    }

    fn history(&self) -> &[crate::common::TransitionRecord] {
        &self.history
    }

    fn set_state(&mut self, state: &str) {
        self.state = state.to_string();
    }

    fn push_history(&mut self, record: crate::common::TransitionRecord) {
        self.history.push(record);
    }
}

// ---------------------------------------------------------------- money/lines

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteTotals {
    pub freight_minor: i64,
    pub tax_minor: i64,
    /// Positive amount subtracted from subtotal + freight + tax.
    pub discount_minor: i64,
}

impl QuoteTotals {
    pub fn new(
        freight_minor: i64,
        tax_minor: i64,
        discount_minor: i64,
    ) -> Result<Self, CommercialError> {
        if freight_minor < 0 || tax_minor < 0 || discount_minor < 0 {
            return Err(CommercialError::InvalidLineInput(
                "freight/tax/discount must be non-negative".to_string(),
            ));
        }
        Ok(Self {
            freight_minor,
            tax_minor,
            discount_minor,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotationLine {
    pub line_id: String,
    pub description: String,
    pub quantity: i64,
    pub uom: String,
    pub unit_price_minor: i64,
    pub currency: String,
}

impl QuotationLine {
    pub fn new(
        line_id: impl Into<String>,
        description: impl Into<String>,
        quantity: i64,
        uom: impl Into<String>,
        unit_price_minor: i64,
        currency: &str,
    ) -> Result<Self, CommercialError> {
        let line_id = line_id.into();
        let uom = uom.into();
        let currency = normalize_currency(currency).map_err(CommercialError::from)?;
        if line_id.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "line_id must not be empty".to_string(),
            ));
        }
        if quantity < 0 {
            return Err(CommercialError::InvalidLineInput(
                "quantity must be non-negative".to_string(),
            ));
        }
        if unit_price_minor < 0 {
            return Err(CommercialError::InvalidLineInput(
                "unit price must be non-negative".to_string(),
            ));
        }
        if uom.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "uom must not be empty".to_string(),
            ));
        }
        Ok(Self {
            line_id,
            description: description.into(),
            quantity,
            uom,
            unit_price_minor,
            currency,
        })
    }

    pub fn extended_minor(&self) -> Result<i64, CommercialError> {
        extended_minor(self.quantity, self.unit_price_minor).map_err(domain_validation)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RfqLine {
    pub line_id: String,
    pub description: String,
    pub quantity: i64,
    pub uom: String,
    /// Published reference price for the line. `None` means no price basis
    /// was published, so a quote price only has to be non-negative.
    pub reference_unit_price_minor: Option<i64>,
    pub currency: String,
}

impl RfqLine {
    pub fn new(
        line_id: impl Into<String>,
        description: impl Into<String>,
        quantity: i64,
        uom: impl Into<String>,
        reference_unit_price_minor: Option<i64>,
        currency: &str,
    ) -> Result<Self, CommercialError> {
        let line_id = line_id.into();
        let uom = uom.into();
        let currency = normalize_currency(currency).map_err(CommercialError::from)?;
        if line_id.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "line_id must not be empty".to_string(),
            ));
        }
        if quantity <= 0 {
            return Err(CommercialError::InvalidLineInput(
                "quantity must be positive".to_string(),
            ));
        }
        if uom.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "uom must not be empty".to_string(),
            ));
        }
        if let Some(reference) = reference_unit_price_minor {
            if reference < 0 {
                return Err(CommercialError::InvalidLineInput(
                    "reference price must be non-negative".to_string(),
                ));
            }
        }
        Ok(Self {
            line_id,
            description: description.into(),
            quantity,
            uom,
            reference_unit_price_minor,
            currency,
        })
    }

    pub fn extended_minor(&self) -> Result<i64, CommercialError> {
        let price = self.reference_unit_price_minor.unwrap_or(0);
        extended_minor(self.quantity, price).map_err(domain_validation)
    }
}

// ---------------------------------------------------------------- requirement/rfq

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetBasis {
    Target,
    Ceiling,
    Unknown,
}

impl BudgetBasis {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::Ceiling => "ceiling",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequirementStatus {
    Draft,
    Specified,
    Released,
    Awarded,
    Withdrawn,
    Expired,
}

impl RequirementStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Specified => "specified",
            Self::Released => "released",
            Self::Awarded => "awarded",
            Self::Withdrawn => "withdrawn",
            Self::Expired => "expired",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Requirement {
    core: EntityCore,
    pub title: String,
    pub currency: String,
    pub lines: Vec<RfqLine>,
    pub budget_minor: Option<i64>,
    pub budget_basis: BudgetBasis,
    pub terminal_reason: Option<String>,
    pub awarded_award_id: Option<String>,
}

impl Requirement {
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        currency: &str,
        lines: Vec<RfqLine>,
        budget_minor: Option<i64>,
        budget_basis: BudgetBasis,
    ) -> Result<Self, CommercialError> {
        let id = id.into();
        let title = title.into();
        let currency = normalize_currency(currency).map_err(CommercialError::from)?;
        if id.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "requirement id must not be empty".to_string(),
            ));
        }
        if title.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "requirement title must not be empty".to_string(),
            ));
        }
        if lines.is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "requirement must have at least one line".to_string(),
            ));
        }
        if let Some(budget) = budget_minor {
            if budget < 0 {
                return Err(CommercialError::InvalidLineInput(
                    "budget must be non-negative".to_string(),
                ));
            }
        }
        for line in &lines {
            if line.currency != currency {
                return Err(CommercialError::CurrencyMismatch {
                    expected: currency.clone(),
                    actual: line.currency.clone(),
                });
            }
        }
        Ok(Self {
            core: EntityCore::new("requirement", id, "draft", 1),
            title,
            currency,
            lines,
            budget_minor,
            budget_basis,
            terminal_reason: None,
            awarded_award_id: None,
        })
    }

    pub fn specify(&mut self, cmd: &TransitionCmd) -> Result<Option<DomainEvent>, CommercialError> {
        if self.lines.is_empty() {
            return Err(CommercialError::Validation(
                "requirement is incomplete: no lines".to_string(),
            ));
        }
        apply_transition(self, cmd, "specified", &[("draft", "specified")])
    }

    pub fn release(&mut self, cmd: &TransitionCmd) -> Result<Option<DomainEvent>, CommercialError> {
        apply_transition(self, cmd, "released", &[("specified", "released")])
    }

    pub fn withdraw(
        &mut self,
        cmd: &TransitionCmd,
        reason: &str,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        if reason.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "withdrawal reason must not be empty".to_string(),
            ));
        }
        let event = apply_transition(
            self,
            cmd,
            "withdrawn",
            &[("specified", "withdrawn"), ("released", "withdrawn")],
        )?;
        if event.is_some() {
            self.terminal_reason = Some(reason.to_string());
        }
        Ok(event)
    }

    pub fn expire(&mut self, cmd: &TransitionCmd) -> Result<Option<DomainEvent>, CommercialError> {
        let event = apply_transition(self, cmd, "expired", &[("released", "expired")])?;
        if event.is_some() {
            self.terminal_reason = Some("no award by policy date".to_string());
        }
        Ok(event)
    }

    pub fn mark_awarded(
        &mut self,
        cmd: &TransitionCmd,
        award: &Award,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        if award.status != AwardStatus::Approved {
            return Err(CommercialError::Validation(
                "award must be approved before the requirement can be awarded".to_string(),
            ));
        }
        if award.requirement_id != self.id() || award.requirement_revision != self.revision() {
            return Err(CommercialError::AwardRfqMismatch {
                award: award.requirement_id.clone(),
                quotation: self.id().to_string(),
            });
        }
        let event = apply_transition(self, cmd, "awarded", &[("released", "awarded")])?;
        if event.is_some() {
            self.awarded_award_id = Some(award.id().to_string());
        }
        Ok(event)
    }

    pub fn status(&self) -> RequirementStatus {
        match self.core.state() {
            "draft" => RequirementStatus::Draft,
            "specified" => RequirementStatus::Specified,
            "released" => RequirementStatus::Released,
            "awarded" => RequirementStatus::Awarded,
            "withdrawn" => RequirementStatus::Withdrawn,
            "expired" => RequirementStatus::Expired,
            other => panic!("unknown requirement state: {other}"),
        }
    }
}

delegate_entity!(Requirement, core);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RfqStatus {
    Draft,
    Published,
    Closed,
    Evaluated,
    Awarded,
    Cancelled,
    Expired,
    Withdrawn,
}

impl RfqStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Published => "published",
            Self::Closed => "closed",
            Self::Evaluated => "evaluated",
            Self::Awarded => "awarded",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
            Self::Withdrawn => "withdrawn",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Rfq {
    core: EntityCore,
    pub requirement_id: String,
    pub requirement_revision: u32,
    pub title: String,
    pub currency: String,
    pub lines: Vec<RfqLine>,
    pub response_deadline: String,
    pub awarded_award_id: Option<String>,
}

impl Rfq {
    pub fn new(
        id: impl Into<String>,
        requirement_id: impl Into<String>,
        requirement_revision: u32,
        title: impl Into<String>,
        lines: Vec<RfqLine>,
        response_deadline: impl Into<String>,
    ) -> Result<Self, CommercialError> {
        let id = id.into();
        let requirement_id = requirement_id.into();
        let title = title.into();
        let response_deadline = response_deadline.into();
        if id.trim().is_empty() || requirement_id.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "RFQ id and requirement id must not be empty".to_string(),
            ));
        }
        if title.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "RFQ title must not be empty".to_string(),
            ));
        }
        if lines.is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "RFQ must have at least one line".to_string(),
            ));
        }
        parse_date(&response_deadline).map_err(CommercialError::from)?;
        let currency = lines[0].currency.clone();
        if lines.iter().any(|line| line.currency != currency) {
            return Err(CommercialError::CurrencyMismatch {
                expected: currency.clone(),
                actual: lines
                    .iter()
                    .find(|line| line.currency != currency)
                    .map(|line| line.currency.clone())
                    .unwrap_or_else(|| currency.clone()),
            });
        }
        Ok(Self {
            core: EntityCore::new("rfq", id, "draft", 1),
            requirement_id,
            requirement_revision,
            title,
            currency,
            lines,
            response_deadline,
            awarded_award_id: None,
        })
    }

    pub fn publish(
        &mut self,
        cmd: &TransitionCmd,
        registry: &ApprovalRegistry,
        at: &str,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        if self.lines.is_empty() {
            return Err(CommercialError::Validation(
                "cannot publish an empty RFQ".to_string(),
            ));
        }
        let deadline = parse_date(&self.response_deadline).map_err(CommercialError::from)?;
        if deadline
            < parse_instant(at)
                .map_err(CommercialError::from)?
                .date_naive()
        {
            return Err(CommercialError::Validation(
                "cannot publish an RFQ after its response deadline".to_string(),
            ));
        }
        registry.require(
            cmd.approval_id.as_deref(),
            crate::common::Action::PublishRfq,
            self.id(),
            self.revision(),
            None,
            at,
        )?;
        apply_transition(self, cmd, "published", &[("draft", "published")])
    }

    pub fn close(&mut self, cmd: &TransitionCmd) -> Result<Option<DomainEvent>, CommercialError> {
        apply_transition(self, cmd, "closed", &[("published", "closed")])
    }

    pub fn evaluate(
        &mut self,
        cmd: &TransitionCmd,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        apply_transition(self, cmd, "evaluated", &[("closed", "evaluated")])
    }

    pub fn cancel(
        &mut self,
        cmd: &TransitionCmd,
        reason: &str,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        if reason.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "cancellation reason must not be empty".to_string(),
            ));
        }
        apply_transition(
            self,
            cmd,
            "cancelled",
            &[("published", "cancelled"), ("closed", "cancelled")],
        )
    }

    pub fn expire(&mut self, cmd: &TransitionCmd) -> Result<Option<DomainEvent>, CommercialError> {
        apply_transition(
            self,
            cmd,
            "expired",
            &[("published", "expired"), ("closed", "expired")],
        )
    }

    pub fn withdraw(
        &mut self,
        cmd: &TransitionCmd,
        reason: &str,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        if reason.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "withdrawal reason must not be empty".to_string(),
            ));
        }
        apply_transition(
            self,
            cmd,
            "withdrawn",
            &[("published", "withdrawn"), ("closed", "withdrawn")],
        )
    }

    pub fn mark_awarded(
        &mut self,
        cmd: &TransitionCmd,
        award: &Award,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        if award.status != AwardStatus::Approved {
            return Err(CommercialError::Validation(
                "award must be approved before the RFQ can be awarded".to_string(),
            ));
        }
        if award.rfq_id != self.id() {
            return Err(CommercialError::AwardRfqMismatch {
                award: award.rfq_id.clone(),
                quotation: self.id().to_string(),
            });
        }
        if award.requirement_id != self.requirement_id
            || award.requirement_revision != self.requirement_revision
        {
            return Err(CommercialError::AwardRfqMismatch {
                award: award.requirement_id.clone(),
                quotation: self.requirement_id.clone(),
            });
        }
        let event = apply_transition(self, cmd, "awarded", &[("evaluated", "awarded")])?;
        if event.is_some() {
            self.awarded_award_id = Some(award.id().to_string());
        }
        Ok(event)
    }

    pub fn status(&self) -> RfqStatus {
        match self.core.state() {
            "draft" => RfqStatus::Draft,
            "published" => RfqStatus::Published,
            "closed" => RfqStatus::Closed,
            "evaluated" => RfqStatus::Evaluated,
            "awarded" => RfqStatus::Awarded,
            "cancelled" => RfqStatus::Cancelled,
            "expired" => RfqStatus::Expired,
            "withdrawn" => RfqStatus::Withdrawn,
            other => panic!("unknown RFQ state: {other}"),
        }
    }
}

delegate_entity!(Rfq, core);

// ---------------------------------------------------------------- quotation

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotationStatus {
    Draft,
    Submitted,
    Received,
    UnderReview,
    Accepted,
    Rejected,
    Expired,
    Superseded,
    Withdrawn,
}

impl QuotationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Submitted => "submitted",
            Self::Received => "received",
            Self::UnderReview => "under_review",
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
            Self::Superseded => "superseded",
            Self::Withdrawn => "withdrawn",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Quotation {
    core: EntityCore,
    pub rfq_id: String,
    pub supplier_id: String,
    pub currency: String,
    pub lines: Vec<QuotationLine>,
    pub totals: QuoteTotals,
    pub incoterm: String,
    pub valid_until: String,
}

impl Quotation {
    #[allow(clippy::too_many_arguments)]
    /// Build a quotation from explicit line/totals/terms inputs.
    pub fn new(
        id: impl Into<String>,
        rfq_id: impl Into<String>,
        supplier_id: impl Into<String>,
        revision: u32,
        currency: &str,
        lines: Vec<QuotationLine>,
        totals: QuoteTotals,
        incoterm: impl Into<String>,
        valid_until: impl Into<String>,
    ) -> Result<Self, CommercialError> {
        let id = id.into();
        let rfq_id = rfq_id.into();
        let supplier_id = supplier_id.into();
        let currency = normalize_currency(currency).map_err(CommercialError::from)?;
        let incoterm = incoterm.into();
        let valid_until = valid_until.into();
        if id.trim().is_empty() || rfq_id.trim().is_empty() || supplier_id.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "quotation id, RFQ id, and supplier id must not be empty".to_string(),
            ));
        }
        if lines.is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "quotation must have at least one line".to_string(),
            ));
        }
        if incoterm.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "incoterm must not be empty".to_string(),
            ));
        }
        parse_date(&valid_until).map_err(CommercialError::from)?;
        for line in &lines {
            if line.currency != currency {
                return Err(CommercialError::CurrencyMismatch {
                    expected: currency.clone(),
                    actual: line.currency.clone(),
                });
            }
        }
        // Materialize the total now so a malformed quote fails at intake,
        // not later during award validation.
        let _ = quote_total_minor(&lines, &totals, &currency)?;
        Ok(Self {
            core: EntityCore::new("quotation", id, "draft", revision),
            rfq_id,
            supplier_id,
            currency,
            lines,
            totals,
            incoterm: incoterm.trim().to_ascii_uppercase(),
            valid_until,
        })
    }

    pub fn subtotal_minor(&self) -> Result<i64, CommercialError> {
        let lines: Vec<(i64, i64)> = self
            .lines
            .iter()
            .map(|line| (line.quantity, line.unit_price_minor))
            .collect();
        sum_extended(&lines, &self.currency)
            .map(|money| money.minor_units)
            .map_err(domain_validation)
    }

    pub fn total_minor(&self) -> Result<i64, CommercialError> {
        quote_total_minor(&self.lines, &self.totals, &self.currency)
    }

    pub fn submit(&mut self, cmd: &TransitionCmd) -> Result<Option<DomainEvent>, CommercialError> {
        apply_transition(self, cmd, "submitted", &[("draft", "submitted")])
    }

    pub fn receive(&mut self, cmd: &TransitionCmd) -> Result<Option<DomainEvent>, CommercialError> {
        apply_transition(self, cmd, "received", &[("submitted", "received")])
    }

    pub fn begin_review(
        &mut self,
        cmd: &TransitionCmd,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        apply_transition(self, cmd, "under_review", &[("received", "under_review")])
    }

    /// Accept a quotation after buyer review. Acceptance is not the award:
    /// the award still needs its own approval bound to the award revision and
    /// amount. Pending/denied/expired approvals never authorize this.
    pub fn accept(
        &mut self,
        cmd: &TransitionCmd,
        registry: &ApprovalRegistry,
        at: &str,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        if self.status() != QuotationStatus::UnderReview {
            return Err(invalid_transition(
                "quotation",
                self.status().as_str(),
                "accepted",
                "quotation must be under review",
            ));
        }
        let valid_until = parse_date(&self.valid_until).map_err(CommercialError::from)?;
        let at_date = parse_instant(at)
            .map_err(CommercialError::from)?
            .date_naive();
        if valid_until < at_date {
            return Err(CommercialError::QuoteExpired {
                quotation_id: self.id().to_string(),
                valid_until: self.valid_until.clone(),
                at: at.to_string(),
            });
        }
        let total = self.total_minor()?;
        let amount = Money::new(total, &self.currency).map_err(CommercialError::from)?;
        registry.require(
            cmd.approval_id.as_deref(),
            crate::common::Action::AcceptQuotation,
            self.id(),
            self.revision(),
            Some(amount),
            at,
        )?;
        apply_transition(self, cmd, "accepted", &[("under_review", "accepted")])
    }

    pub fn reject(
        &mut self,
        cmd: &TransitionCmd,
        reason: &str,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        if reason.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "rejection reason must not be empty".to_string(),
            ));
        }
        apply_transition(self, cmd, "rejected", &[("under_review", "rejected")])
    }

    pub fn expire(&mut self, cmd: &TransitionCmd) -> Result<Option<DomainEvent>, CommercialError> {
        apply_transition(
            self,
            cmd,
            "expired",
            &[("received", "expired"), ("under_review", "expired")],
        )
    }

    pub fn supersede(
        &mut self,
        cmd: &TransitionCmd,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        apply_transition(
            self,
            cmd,
            "superseded",
            &[
                ("submitted", "superseded"),
                ("received", "superseded"),
                ("under_review", "superseded"),
            ],
        )
    }

    pub fn withdraw(
        &mut self,
        cmd: &TransitionCmd,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        apply_transition(
            self,
            cmd,
            "withdrawn",
            &[
                ("draft", "withdrawn"),
                ("submitted", "withdrawn"),
                ("received", "withdrawn"),
                ("under_review", "withdrawn"),
            ],
        )
    }

    pub fn status(&self) -> QuotationStatus {
        match self.core.state() {
            "draft" => QuotationStatus::Draft,
            "submitted" => QuotationStatus::Submitted,
            "received" => QuotationStatus::Received,
            "under_review" => QuotationStatus::UnderReview,
            "accepted" => QuotationStatus::Accepted,
            "rejected" => QuotationStatus::Rejected,
            "expired" => QuotationStatus::Expired,
            "superseded" => QuotationStatus::Superseded,
            "withdrawn" => QuotationStatus::Withdrawn,
            other => panic!("unknown quotation state: {other}"),
        }
    }
}

delegate_entity!(Quotation, core);

// ---------------------------------------------------------------- quote vs RFQ

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineComparison {
    pub line_id: String,
    pub rfq_quantity: i64,
    pub quote_quantity: i64,
    pub rfq_reference_unit_price_minor: Option<i64>,
    pub quote_unit_price_minor: i64,
    pub rfq_extended_minor: Option<i64>,
    pub quote_extended_minor: i64,
    pub extended_delta_minor: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuoteComparison {
    pub lines: Vec<LineComparison>,
    pub rfq_subtotal_minor: Option<i64>,
    pub quote_subtotal_minor: i64,
    pub subtotal_delta_minor: Option<i64>,
    pub freight_minor: i64,
    pub tax_minor: i64,
    pub discount_minor: i64,
    pub quote_total_minor: i64,
    pub rfq_reference_total_minor: Option<i64>,
    pub total_delta_minor: Option<i64>,
}

/// Validate a quotation line-by-line against an RFQ and reconcile totals.
///
/// Rules: one currency end to end; every quote line maps to an RFQ line by
/// `line_id` (and vice versa); UOM and quantity match exactly; quote prices
/// are non-negative and no higher than a published RFQ reference price;
/// freight/tax/discount are non-negative; totals are computed in minor units
/// with checked arithmetic. Any failure is a typed error, never a silent
/// adjustment or a floating-point conversion.
pub fn compare_quote_to_rfq(
    rfq: &Rfq,
    quote: &Quotation,
) -> Result<QuoteComparison, CommercialError> {
    if quote.currency != rfq.currency {
        return Err(CommercialError::CurrencyMismatch {
            expected: rfq.currency.clone(),
            actual: quote.currency.clone(),
        });
    }

    let mut rfq_by_id: HashMap<&str, &RfqLine> = HashMap::new();
    for line in &rfq.lines {
        if rfq_by_id.insert(line.line_id.as_str(), line).is_some() {
            return Err(CommercialError::DuplicateLineId {
                line_id: line.line_id.clone(),
            });
        }
    }

    let mut quoted_ids: HashSet<&str> = HashSet::new();
    let mut comparisons = Vec::with_capacity(quote.lines.len());
    for quote_line in &quote.lines {
        if !quoted_ids.insert(quote_line.line_id.as_str()) {
            return Err(CommercialError::DuplicateLineId {
                line_id: quote_line.line_id.clone(),
            });
        }
        let rfq_line = rfq_by_id.get(quote_line.line_id.as_str()).ok_or_else(|| {
            CommercialError::UnknownQuoteLine {
                line_id: quote_line.line_id.clone(),
            }
        })?;
        if quote_line.currency != rfq.currency {
            return Err(CommercialError::CurrencyMismatch {
                expected: rfq.currency.clone(),
                actual: quote_line.currency.clone(),
            });
        }
        if quote_line.quantity != rfq_line.quantity {
            return Err(CommercialError::QuantityMismatch {
                line_id: quote_line.line_id.clone(),
                rfq: rfq_line.quantity,
                quote: quote_line.quantity,
            });
        }
        if quote_line.uom != rfq_line.uom {
            return Err(CommercialError::UomMismatch {
                line_id: quote_line.line_id.clone(),
                rfq: rfq_line.uom.clone(),
                quote: quote_line.uom.clone(),
            });
        }
        if quote_line.unit_price_minor < 0 {
            return Err(CommercialError::InvalidLineInput(format!(
                "line {} has a negative unit price",
                quote_line.line_id
            )));
        }
        if let Some(reference) = rfq_line.reference_unit_price_minor {
            if quote_line.unit_price_minor > reference {
                return Err(CommercialError::QuoteLineAboveReference {
                    line_id: quote_line.line_id.clone(),
                    reference,
                    quoted: quote_line.unit_price_minor,
                });
            }
        }
        let rfq_extended = rfq_line.extended_minor()?;
        let quote_extended = quote_line.extended_minor()?;
        comparisons.push(LineComparison {
            line_id: quote_line.line_id.clone(),
            rfq_quantity: rfq_line.quantity,
            quote_quantity: quote_line.quantity,
            rfq_reference_unit_price_minor: rfq_line.reference_unit_price_minor,
            quote_unit_price_minor: quote_line.unit_price_minor,
            rfq_extended_minor: Some(rfq_extended),
            quote_extended_minor: quote_extended,
            extended_delta_minor: Some(quote_extended - rfq_extended),
        });
    }

    for rfq_line in &rfq.lines {
        if !quoted_ids.contains(rfq_line.line_id.as_str()) {
            return Err(CommercialError::MissingQuoteLine {
                line_id: rfq_line.line_id.clone(),
            });
        }
    }

    let quote_subtotal = quote.subtotal_minor()?;
    let quote_total = quote.total_minor()?;

    let rfq_subtotal = if rfq
        .lines
        .iter()
        .all(|line| line.reference_unit_price_minor.is_some())
    {
        let mut total = 0_i64;
        for line in &rfq.lines {
            let reference = line.reference_unit_price_minor.unwrap_or(0);
            total = total
                .checked_add(extended_minor(line.quantity, reference).map_err(domain_validation)?)
                .ok_or_else(|| {
                    CommercialError::TotalsOverflow("RFQ reference subtotal overflow".to_string())
                })?;
        }
        Some(total)
    } else {
        None
    };
    let rfq_total = rfq_subtotal; // RFQ lines carry no freight/tax/discount.

    let subtotal_delta = match (rfq_subtotal, quote_subtotal) {
        (Some(rfq), quote) => Some(quote.checked_sub(rfq).ok_or_else(|| {
            CommercialError::TotalsOverflow("subtotal delta overflow".to_string())
        })?),
        (None, _) => None,
    };
    let total_delta =
        match (rfq_total, quote_total) {
            (Some(rfq), quote) => Some(quote.checked_sub(rfq).ok_or_else(|| {
                CommercialError::TotalsOverflow("total delta overflow".to_string())
            })?),
            (None, _) => None,
        };

    Ok(QuoteComparison {
        lines: comparisons,
        rfq_subtotal_minor: rfq_subtotal,
        quote_subtotal_minor: quote_subtotal,
        subtotal_delta_minor: subtotal_delta,
        freight_minor: quote.totals.freight_minor,
        tax_minor: quote.totals.tax_minor,
        discount_minor: quote.totals.discount_minor,
        quote_total_minor: quote_total,
        rfq_reference_total_minor: rfq_total,
        total_delta_minor: total_delta,
    })
}

fn quote_total_minor(
    lines: &[QuotationLine],
    totals: &QuoteTotals,
    currency: &str,
) -> Result<i64, CommercialError> {
    let lines: Vec<(i64, i64)> = lines
        .iter()
        .map(|line| (line.quantity, line.unit_price_minor))
        .collect();
    let money = order_totals(
        &lines,
        totals.freight_minor,
        totals.tax_minor,
        totals.discount_minor,
        currency,
    )
    .map_err(domain_validation)?;
    Ok(money.minor_units)
}

// ---------------------------------------------------------------- negotiation

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NegotiationStatus {
    Draft,
    Open,
    RoundsInProgress,
    RoundProposed,
    RoundAgreed,
    RoundRejected,
    ConcludedAgreed,
    ConcludedFailed,
    Expired,
    Abandoned,
}

impl NegotiationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Open => "open",
            Self::RoundsInProgress => "rounds_in_progress",
            Self::RoundProposed => "round_proposed",
            Self::RoundAgreed => "round_agreed",
            Self::RoundRejected => "round_rejected",
            Self::ConcludedAgreed => "concluded_agreed",
            Self::ConcludedFailed => "concluded_failed",
            Self::Expired => "expired",
            Self::Abandoned => "abandoned",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NegotiationRoundStatus {
    Proposed,
    Agreed,
    Rejected,
    Expired,
}

impl NegotiationRoundStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Agreed => "agreed",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NegotiationConclusion {
    Agreed,
    Failed,
}

impl NegotiationConclusion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agreed => "agreed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NegotiationMandate {
    /// Highest total the buyer will pay (inclusive).
    pub ceiling_minor: i64,
    /// Lowest total the buyer will accept (inclusive); below this is a
    /// walk-away, not a concession.
    pub floor_minor: i64,
    pub currency: String,
    pub allowed_incoterms: Vec<String>,
    pub max_lead_time_days: Option<i32>,
}

impl NegotiationMandate {
    pub fn new(
        ceiling_minor: i64,
        floor_minor: i64,
        currency: &str,
        allowed_incoterms: Vec<String>,
        max_lead_time_days: Option<i32>,
    ) -> Result<Self, CommercialError> {
        if floor_minor < 0 || ceiling_minor < floor_minor {
            return Err(CommercialError::InvalidMandate {
                floor: floor_minor,
                ceiling: ceiling_minor,
            });
        }
        let currency = normalize_currency(currency).map_err(CommercialError::from)?;
        let mut allowed_incoterms: Vec<String> = allowed_incoterms
            .into_iter()
            .map(|incoterm| incoterm.trim().to_ascii_uppercase())
            .filter(|incoterm| !incoterm.is_empty())
            .collect();
        allowed_incoterms.sort();
        allowed_incoterms.dedup();
        if allowed_incoterms.is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "mandate must allow at least one incoterm".to_string(),
            ));
        }
        if let Some(max) = max_lead_time_days {
            if max < 0 {
                return Err(CommercialError::InvalidLineInput(
                    "max lead time must be non-negative".to_string(),
                ));
            }
        }
        Ok(Self {
            ceiling_minor,
            floor_minor,
            currency,
            allowed_incoterms,
            max_lead_time_days,
        })
    }

    pub fn validate_total(&self, total_minor: i64) -> Result<(), CommercialError> {
        if total_minor < self.floor_minor || total_minor > self.ceiling_minor {
            return Err(CommercialError::OutsideMandate {
                total: total_minor,
                floor: self.floor_minor,
                ceiling: self.ceiling_minor,
            });
        }
        Ok(())
    }

    pub fn validate_terms(
        &self,
        incoterm: &str,
        lead_time_days: i32,
    ) -> Result<(), CommercialError> {
        let incoterm = incoterm.trim().to_ascii_uppercase();
        if !self.allowed_incoterms.contains(&incoterm) {
            return Err(CommercialError::OutsideMandateTerms {
                incoterm,
                lead_time_days,
                max_lead_time_days: self.max_lead_time_days.unwrap_or(i32::MAX),
            });
        }
        if let Some(max) = self.max_lead_time_days {
            if lead_time_days > max {
                return Err(CommercialError::OutsideMandateTerms {
                    incoterm,
                    lead_time_days,
                    max_lead_time_days: max,
                });
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoundProposal {
    pub proposed_by: String,
    pub total_minor: i64,
    pub currency: String,
    pub incoterm: String,
    pub lead_time_days: i32,
    pub rationale: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NegotiationRound {
    pub number: u32,
    pub proposed_by: String,
    pub total_minor: i64,
    pub currency: String,
    pub incoterm: String,
    pub lead_time_days: i32,
    pub rationale: String,
    pub status: NegotiationRoundStatus,
    pub approval_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct NegotiationSession {
    core: EntityCore,
    pub id: String,
    pub rfq_id: String,
    pub supplier_id: String,
    pub mandate: NegotiationMandate,
    pub rounds: Vec<NegotiationRound>,
    pub agreed_round: Option<u32>,
    pub conclusion: Option<NegotiationConclusion>,
    pub conclusion_note: Option<String>,
}

fn drain(
    result: Result<Option<DomainEvent>, CommercialError>,
    events: &mut Vec<DomainEvent>,
) -> Result<(), CommercialError> {
    if let Some(event) = result? {
        events.push(event);
    }
    Ok(())
}

impl NegotiationSession {
    pub fn new(
        id: impl Into<String>,
        rfq_id: impl Into<String>,
        supplier_id: impl Into<String>,
        mandate: NegotiationMandate,
    ) -> Result<Self, CommercialError> {
        let id = id.into();
        let rfq_id = rfq_id.into();
        let supplier_id = supplier_id.into();
        if id.trim().is_empty() || rfq_id.trim().is_empty() || supplier_id.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "negotiation id, RFQ id, and supplier id must not be empty".to_string(),
            ));
        }
        Ok(Self {
            core: EntityCore::new("negotiation_session", id.clone(), "draft", 1),
            id,
            rfq_id,
            supplier_id,
            mandate,
            rounds: Vec::new(),
            agreed_round: None,
            conclusion: None,
            conclusion_note: None,
        })
    }

    pub fn open(&mut self, cmd: &TransitionCmd) -> Result<Vec<DomainEvent>, CommercialError> {
        let mut events = Vec::new();
        drain(
            apply_transition(self, cmd, "open", &[("draft", "open")]),
            &mut events,
        )?;
        Ok(events)
    }

    /// Record one proposal inside the mandate. A proposal is a draft gate:
    /// nothing is sent to a counterparty until the round is approved. The
    /// price/terms are checked before any state changes, so an out-of-mandate
    /// round never mutates the session.
    pub fn propose_round(
        &mut self,
        cmd: &TransitionCmd,
        proposal: &RoundProposal,
    ) -> Result<Vec<DomainEvent>, CommercialError> {
        if proposal.currency != self.mandate.currency {
            return Err(CommercialError::CurrencyMismatch {
                expected: self.mandate.currency.clone(),
                actual: proposal.currency.clone(),
            });
        }
        self.mandate.validate_total(proposal.total_minor)?;
        self.mandate
            .validate_terms(&proposal.incoterm, proposal.lead_time_days)?;
        if proposal.proposed_by.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "proposer must not be empty".to_string(),
            ));
        }
        if proposal.rationale.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "proposal rationale must not be empty".to_string(),
            ));
        }

        // Replaying the exact proposal that already produced the current
        // round is a no-op. The intermediate "open -> rounds_in_progress"
        // step uses a derived key so the command key is bound once, to the
        // transition it owns (the round proposal).
        if self.core.state() == "round_proposed"
            && self.core.history().last().is_some_and(|record| {
                record.idempotency_key == cmd.idempotency_key && record.to == "round_proposed"
            })
            && self.rounds.last().is_some_and(|round| {
                round.total_minor == proposal.total_minor
                    && round.currency == proposal.currency
                    && round.incoterm == proposal.incoterm.trim().to_ascii_uppercase()
                    && round.lead_time_days == proposal.lead_time_days
                    && round.proposed_by == proposal.proposed_by
            })
        {
            return Ok(Vec::new());
        }

        let mut events = Vec::new();
        let state = self.core.state().to_string();
        match state.as_str() {
            "draft" => {
                return Err(invalid_transition(
                    "negotiation_session",
                    "draft",
                    "round_proposed",
                    "session must be opened before a proposal",
                ))
            }
            "open" => {
                let advanced = TransitionCmd::new(
                    format!("{}:open", cmd.idempotency_key),
                    cmd.actor.clone(),
                    cmd.at.clone(),
                )
                .with_approval(cmd.approval_id.clone());
                drain(
                    apply_transition(
                        self,
                        &advanced,
                        "rounds_in_progress",
                        &[("open", "rounds_in_progress")],
                    ),
                    &mut events,
                )?;
                drain(
                    apply_transition(
                        self,
                        cmd,
                        "round_proposed",
                        &[("rounds_in_progress", "round_proposed")],
                    ),
                    &mut events,
                )?;
            }
            "rounds_in_progress" => {
                drain(
                    apply_transition(
                        self,
                        cmd,
                        "round_proposed",
                        &[("rounds_in_progress", "round_proposed")],
                    ),
                    &mut events,
                )?;
            }
            "round_agreed" => {
                let advanced = TransitionCmd::new(
                    format!("{}:advance", cmd.idempotency_key),
                    cmd.actor.clone(),
                    cmd.at.clone(),
                )
                .with_approval(cmd.approval_id.clone());
                drain(
                    apply_transition(
                        self,
                        &advanced,
                        "rounds_in_progress",
                        &[("round_agreed", "rounds_in_progress")],
                    ),
                    &mut events,
                )?;
                drain(
                    apply_transition(
                        self,
                        cmd,
                        "round_proposed",
                        &[("rounds_in_progress", "round_proposed")],
                    ),
                    &mut events,
                )?;
            }
            other => {
                return Err(invalid_transition(
                    "negotiation_session",
                    other,
                    "round_proposed",
                    "a proposal is already pending or the session is terminal",
                ))
            }
        }

        let number = self.rounds.len() as u32 + 1;
        self.rounds.push(NegotiationRound {
            number,
            proposed_by: proposal.proposed_by.clone(),
            total_minor: proposal.total_minor,
            currency: proposal.currency.clone(),
            incoterm: proposal.incoterm.trim().to_ascii_uppercase(),
            lead_time_days: proposal.lead_time_days,
            rationale: proposal.rationale.clone(),
            status: NegotiationRoundStatus::Proposed,
            approval_id: None,
        });
        Ok(events)
    }

    pub fn respond_round(
        &mut self,
        cmd: &TransitionCmd,
        approved: bool,
        approval_id: Option<String>,
    ) -> Result<Vec<DomainEvent>, CommercialError> {
        let from = self.core.state().to_string();
        if from != "round_proposed" {
            return Err(invalid_transition(
                "negotiation_session",
                &from,
                if approved {
                    "round_agreed"
                } else {
                    "round_rejected"
                },
                "a round proposal is not pending",
            ));
        }
        let number = self
            .rounds
            .last()
            .map(|round| round.number)
            .ok_or_else(|| CommercialError::Validation("no round to respond to".to_string()))?;
        let target = if approved {
            "round_agreed"
        } else {
            "round_rejected"
        };
        let allowed = [(from.as_str(), target)];
        let mut events = Vec::new();
        drain(apply_transition(self, cmd, target, &allowed), &mut events)?;
        if let Some(round) = self.rounds.last_mut() {
            round.status = if approved {
                NegotiationRoundStatus::Agreed
            } else {
                NegotiationRoundStatus::Rejected
            };
            if approved {
                round.approval_id = approval_id;
            }
        }
        if approved {
            self.agreed_round = Some(number);
        }
        Ok(events)
    }

    pub fn conclude(
        &mut self,
        cmd: &TransitionCmd,
        agreed: bool,
        note: &str,
    ) -> Result<Vec<DomainEvent>, CommercialError> {
        let from = self.core.state().to_string();
        let target = if agreed {
            "concluded_agreed"
        } else {
            "concluded_failed"
        };
        let allowed: &[(&str, &str)] = match (agreed, from.as_str()) {
            (true, "round_agreed") => &[("round_agreed", "concluded_agreed")],
            (false, "round_rejected") => &[("round_rejected", "concluded_failed")],
            _ => {
                return Err(invalid_transition(
                    "negotiation_session",
                    &from,
                    target,
                    "cannot conclude from the current state",
                ))
            }
        };
        let mut events = Vec::new();
        drain(apply_transition(self, cmd, target, allowed), &mut events)?;
        self.conclusion = Some(if agreed {
            NegotiationConclusion::Agreed
        } else {
            NegotiationConclusion::Failed
        });
        self.conclusion_note = Some(note.to_string());
        if !agreed {
            self.agreed_round = None;
        }
        Ok(events)
    }

    pub fn expire(&mut self, cmd: &TransitionCmd) -> Result<Vec<DomainEvent>, CommercialError> {
        let from = self.core.state().to_string();
        if !matches!(
            from.as_str(),
            "open" | "rounds_in_progress" | "round_proposed" | "round_agreed"
        ) {
            return Err(invalid_transition(
                "negotiation_session",
                &from,
                "expired",
                "session is not active",
            ));
        }
        let allowed = [(from.as_str(), "expired")];
        let mut events = Vec::new();
        drain(
            apply_transition(self, cmd, "expired", &allowed),
            &mut events,
        )?;
        Ok(events)
    }

    pub fn abandon(&mut self, cmd: &TransitionCmd) -> Result<Vec<DomainEvent>, CommercialError> {
        let from = self.core.state().to_string();
        if !matches!(
            from.as_str(),
            "open" | "rounds_in_progress" | "round_proposed" | "round_agreed"
        ) {
            return Err(invalid_transition(
                "negotiation_session",
                &from,
                "abandoned",
                "session is not active",
            ));
        }
        let allowed = [(from.as_str(), "abandoned")];
        let mut events = Vec::new();
        drain(
            apply_transition(self, cmd, "abandoned", &allowed),
            &mut events,
        )?;
        Ok(events)
    }

    pub fn agreed_total_minor(&self) -> Option<i64> {
        self.rounds
            .iter()
            .find(|round| Some(round.number) == self.agreed_round)
            .map(|round| round.total_minor)
    }

    pub fn status(&self) -> NegotiationStatus {
        match self.core.state() {
            "draft" => NegotiationStatus::Draft,
            "open" => NegotiationStatus::Open,
            "rounds_in_progress" => NegotiationStatus::RoundsInProgress,
            "round_proposed" => NegotiationStatus::RoundProposed,
            "round_agreed" => NegotiationStatus::RoundAgreed,
            "round_rejected" => NegotiationStatus::RoundRejected,
            "concluded_agreed" => NegotiationStatus::ConcludedAgreed,
            "concluded_failed" => NegotiationStatus::ConcludedFailed,
            "expired" => NegotiationStatus::Expired,
            "abandoned" => NegotiationStatus::Abandoned,
            other => panic!("unknown negotiation state: {other}"),
        }
    }
}

impl Entity for NegotiationSession {
    fn entity_type(&self) -> &'static str {
        self.core.entity_type()
    }

    fn id(&self) -> &str {
        self.core.id()
    }

    fn state(&self) -> &str {
        self.core.state()
    }

    fn revision(&self) -> u32 {
        self.core.revision()
    }

    fn history(&self) -> &[crate::common::TransitionRecord] {
        self.core.history()
    }

    fn set_state(&mut self, state: &str) {
        self.core.set_state(state);
    }

    fn push_history(&mut self, record: crate::common::TransitionRecord) {
        self.core.push_history(record);
    }

    fn event_namespace(&self) -> &'static str {
        "negotiation"
    }
}

// ---------------------------------------------------------------- award

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AwardStatus {
    PendingApproval,
    Approved,
    Rejected,
    Expired,
}

impl AwardStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PendingApproval => "pending_approval",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Award {
    core: EntityCore,
    pub rfq_id: String,
    pub requirement_id: String,
    pub requirement_revision: u32,
    pub supplier_id: String,
    pub quotation_id: String,
    pub amount_minor: i64,
    pub currency: String,
    pub status: AwardStatus,
    pub approval_id: Option<String>,
    pub decision_note: Option<String>,
    pub created_at: String,
}

impl Award {
    #[allow(clippy::too_many_arguments)]
    /// Build a pending award from explicit commercial terms.
    pub fn new(
        id: impl Into<String>,
        rfq_id: impl Into<String>,
        requirement_id: impl Into<String>,
        requirement_revision: u32,
        supplier_id: impl Into<String>,
        quotation_id: impl Into<String>,
        amount_minor: i64,
        currency: &str,
        created_at: impl Into<String>,
    ) -> Result<Self, CommercialError> {
        let id = id.into();
        let rfq_id = rfq_id.into();
        let requirement_id = requirement_id.into();
        let supplier_id = supplier_id.into();
        let quotation_id = quotation_id.into();
        let currency = normalize_currency(currency).map_err(CommercialError::from)?;
        let created_at = created_at.into();
        if id.trim().is_empty() {
            return Err(CommercialError::InvalidLineInput(
                "award id must not be empty".to_string(),
            ));
        }
        if rfq_id.trim().is_empty()
            || requirement_id.trim().is_empty()
            || supplier_id.trim().is_empty()
            || quotation_id.trim().is_empty()
        {
            return Err(CommercialError::InvalidLineInput(
                "award rfq/requirement/supplier/quotation ids must not be empty".to_string(),
            ));
        }
        if amount_minor < 0 {
            return Err(CommercialError::InvalidLineInput(
                "award amount must be non-negative".to_string(),
            ));
        }
        parse_instant(&created_at).map_err(CommercialError::from)?;
        Ok(Self {
            core: EntityCore::new("award", id, "pending_approval", 1),
            rfq_id,
            requirement_id,
            requirement_revision,
            supplier_id,
            quotation_id,
            amount_minor,
            currency,
            status: AwardStatus::PendingApproval,
            approval_id: None,
            decision_note: None,
            created_at,
        })
    }

    /// Validate an award against the accepted quotation and the buyer mandate.
    /// Checks are pure and read-only; callers decide the transition.
    pub fn validate_against(
        award: &Award,
        quote: &Quotation,
        mandate: &NegotiationMandate,
        at: &str,
    ) -> Result<(), CommercialError> {
        if award.currency != quote.currency {
            return Err(CommercialError::AwardCurrencyMismatch {
                award: award.currency.clone(),
                quotation: quote.currency.clone(),
            });
        }
        if award.currency != mandate.currency {
            return Err(CommercialError::AwardCurrencyMismatch {
                award: award.currency.clone(),
                quotation: mandate.currency.clone(),
            });
        }
        if award.supplier_id != quote.supplier_id {
            return Err(CommercialError::AwardSupplierMismatch {
                award: award.supplier_id.clone(),
                quotation: quote.supplier_id.clone(),
            });
        }
        if award.quotation_id != quote.id() {
            return Err(CommercialError::AwardQuotationMismatch {
                award: award.quotation_id.clone(),
                quotation: quote.id().to_string(),
            });
        }
        if quote.rfq_id != award.rfq_id {
            return Err(CommercialError::AwardRfqMismatch {
                award: award.rfq_id.clone(),
                quotation: quote.rfq_id.clone(),
            });
        }
        if quote.status() != QuotationStatus::Accepted {
            return Err(CommercialError::QuoteNotAccepted {
                quotation_id: quote.id().to_string(),
                status: quote.status().as_str().to_string(),
            });
        }
        let valid_until = parse_date(&quote.valid_until).map_err(CommercialError::from)?;
        let at_date = parse_instant(at)
            .map_err(CommercialError::from)?
            .date_naive();
        if valid_until < at_date {
            return Err(CommercialError::QuoteExpired {
                quotation_id: quote.id().to_string(),
                valid_until: quote.valid_until.clone(),
                at: at.to_string(),
            });
        }
        let total = quote.total_minor()?;
        if award.amount_minor != total {
            return Err(CommercialError::AwardAmountMismatch {
                award: award.amount_minor,
                quotation: total,
            });
        }
        if award.amount_minor < mandate.floor_minor {
            return Err(CommercialError::AwardBelowFloor {
                amount: award.amount_minor,
                floor: mandate.floor_minor,
            });
        }
        if award.amount_minor > mandate.ceiling_minor {
            return Err(CommercialError::AwardOverCeiling {
                amount: award.amount_minor,
                ceiling: mandate.ceiling_minor,
            });
        }
        Ok(())
    }

    /// Approve a pending award. The approval must be approved, unexpired, and
    /// bound to this award's id/revision/amount and the `AwardSupplier`
    /// action. A missing, pending, denied, or expired approval fails before
    /// the state changes.
    pub fn approve(
        &mut self,
        cmd: &TransitionCmd,
        registry: &ApprovalRegistry,
        quote: &Quotation,
        mandate: &NegotiationMandate,
        at: &str,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        if self.status == AwardStatus::Approved {
            let replayed = self.history().last().is_some_and(|record| {
                record.idempotency_key == cmd.idempotency_key && record.to == "approved"
            });
            if replayed {
                return Ok(None);
            }
            return Err(invalid_transition(
                "award",
                self.status.as_str(),
                "approved",
                "award is already approved",
            ));
        }
        if self.status != AwardStatus::PendingApproval {
            return Err(invalid_transition(
                "award",
                self.status.as_str(),
                "approved",
                "award is not pending approval",
            ));
        }
        Self::validate_against(self, quote, mandate, at)?;
        let amount =
            Money::new(self.amount_minor, &self.currency).map_err(CommercialError::from)?;
        registry.require(
            cmd.approval_id.as_deref(),
            crate::common::Action::AwardSupplier,
            self.id(),
            self.revision(),
            Some(amount),
            at,
        )?;
        let event = apply_transition(self, cmd, "approved", &[("pending_approval", "approved")])?;
        if event.is_some() {
            self.status = AwardStatus::Approved;
            self.approval_id = cmd.approval_id.clone();
        }
        Ok(event)
    }

    /// Reject a pending award (buyer/approver decision). Rejection does not
    /// need an approval; it is a recorded decision against the pending award.
    /// Replaying the same idempotency key is a no-op.
    pub fn reject(
        &mut self,
        cmd: &TransitionCmd,
        note: &str,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        if self.status == AwardStatus::Rejected {
            let replayed = self.history().last().is_some_and(|record| {
                record.idempotency_key == cmd.idempotency_key && record.to == "rejected"
            });
            if replayed {
                return Ok(None);
            }
            return Err(invalid_transition(
                "award",
                self.status.as_str(),
                "rejected",
                "award is already rejected",
            ));
        }
        if self.status != AwardStatus::PendingApproval {
            return Err(invalid_transition(
                "award",
                self.status.as_str(),
                "rejected",
                "award is not pending approval",
            ));
        }
        let event = apply_transition(self, cmd, "rejected", &[("pending_approval", "rejected")])?;
        if event.is_some() {
            self.status = AwardStatus::Rejected;
            self.decision_note = Some(note.to_string());
        }
        Ok(event)
    }

    pub fn status(&self) -> AwardStatus {
        match self.core.state() {
            "pending_approval" => AwardStatus::PendingApproval,
            "approved" => AwardStatus::Approved,
            "rejected" => AwardStatus::Rejected,
            "expired" => AwardStatus::Expired,
            other => panic!("unknown award state: {other}"),
        }
    }
}

delegate_entity!(Award, core);

// ---------------------------------------------------------------- visibility

/// Commercial records are private by default. `shared` needs an explicit
/// counterparty scope; `public` never applies to inferred data or contacts.
/// This enforces publication caps; it is not authorization.
pub fn resolve_commercial_visibility(
    requested: Visibility,
    inferred: bool,
    is_contact: bool,
    counterparty_scoped: bool,
) -> Result<Visibility, CommercialError> {
    if requested == Visibility::Shared && !counterparty_scoped {
        return Err(CommercialError::SharedRequiresCounterpartyScope);
    }
    resolve_visibility(requested, inferred, is_contact).map_err(CommercialError::from)
}

// ---------------------------------------------------------------- simulator

#[derive(Clone, Debug)]
pub struct RfqLineSpec {
    pub line_id: String,
    pub description: String,
    pub quantity: i64,
    pub uom: String,
    pub reference_unit_price_minor: Option<i64>,
}

impl RfqLineSpec {
    pub fn new(
        line_id: impl Into<String>,
        description: impl Into<String>,
        quantity: i64,
        uom: impl Into<String>,
        reference_unit_price_minor: Option<i64>,
    ) -> Self {
        Self {
            line_id: line_id.into(),
            description: description.into(),
            quantity,
            uom: uom.into(),
            reference_unit_price_minor,
        }
    }

    fn to_line(&self, currency: &str) -> Result<RfqLine, CommercialError> {
        RfqLine::new(
            &self.line_id,
            &self.description,
            self.quantity,
            &self.uom,
            self.reference_unit_price_minor,
            currency,
        )
    }
}

#[derive(Clone, Debug)]
pub struct QuotationLineSpec {
    pub line_id: String,
    pub description: String,
    pub quantity: i64,
    pub uom: String,
    pub unit_price_minor: i64,
}

impl QuotationLineSpec {
    pub fn new(
        line_id: impl Into<String>,
        description: impl Into<String>,
        quantity: i64,
        uom: impl Into<String>,
        unit_price_minor: i64,
    ) -> Self {
        Self {
            line_id: line_id.into(),
            description: description.into(),
            quantity,
            uom: uom.into(),
            unit_price_minor,
        }
    }

    fn to_line(&self, currency: &str) -> Result<QuotationLine, CommercialError> {
        QuotationLine::new(
            &self.line_id,
            &self.description,
            self.quantity,
            &self.uom,
            self.unit_price_minor,
            currency,
        )
    }
}

#[derive(Clone, Debug)]
pub struct RequirementSpec {
    pub id: String,
    pub title: String,
    pub revision: u32,
    pub currency: String,
    pub lines: Vec<RfqLineSpec>,
    pub budget_minor: Option<i64>,
    pub budget_basis: BudgetBasis,
}

#[derive(Clone, Debug)]
pub struct RfqSpec {
    pub id: String,
    pub requirement_id: String,
    pub requirement_revision: u32,
    pub title: String,
    pub lines: Vec<RfqLineSpec>,
    pub response_deadline: String,
}

#[derive(Clone, Debug)]
pub struct QuotationSpec {
    pub id: String,
    pub rfq_id: String,
    pub supplier_id: String,
    pub revision: u32,
    pub currency: String,
    pub lines: Vec<QuotationLineSpec>,
    pub freight_minor: i64,
    pub tax_minor: i64,
    pub discount_minor: i64,
    pub incoterm: String,
    pub valid_until: String,
}

#[derive(Clone, Debug)]
pub struct NegotiationScript {
    pub session_id: String,
    pub rfq_id: String,
    pub supplier_id: String,
    pub rounds: Vec<RoundProposal>,
    pub conclude: NegotiationConclusion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalMode {
    AutoApprove,
    Deny,
    Expire,
    RequireExternal,
}

#[derive(Clone, Debug)]
pub enum AwardSimulation {
    Award {
        supplier_id: String,
        approval: ApprovalMode,
    },
    Reject {
        supplier_id: String,
        reason: String,
    },
}

#[derive(Clone, Debug)]
pub struct SimulationScenario {
    pub now: String,
    pub buyer: Actor,
    pub approver: Actor,
    pub requirement: RequirementSpec,
    pub rfq: RfqSpec,
    pub quotes: Vec<QuotationSpec>,
    pub negotiation: Option<NegotiationScript>,
    pub mandate: NegotiationMandate,
    pub decision: AwardSimulation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimulationStatus {
    Awarded,
    Rejected,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerEntry {
    pub seq: u64,
    pub at: String,
    pub action: String,
    pub entity_id: String,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct SimulationOutcome {
    pub status: SimulationStatus,
    pub summary: String,
    pub events: Vec<DomainEvent>,
    pub ledger: Vec<LedgerEntry>,
    pub award_id: Option<String>,
    pub supplier_id: Option<String>,
    pub amount_minor: Option<i64>,
    pub currency: Option<String>,
    pub error: Option<CommercialError>,
}

fn outcome(
    status: SimulationStatus,
    summary: impl Into<String>,
    events: Vec<DomainEvent>,
    ledger: Vec<LedgerEntry>,
) -> SimulationOutcome {
    SimulationOutcome {
        status,
        summary: summary.into(),
        events,
        ledger,
        award_id: None,
        supplier_id: None,
        amount_minor: None,
        currency: None,
        error: None,
    }
}

fn failed_result(
    summary: &str,
    error: CommercialError,
    events: Vec<DomainEvent>,
    ledger: Vec<LedgerEntry>,
) -> SimulationOutcome {
    let mut result = outcome(
        SimulationStatus::Failed,
        summary.to_string(),
        events,
        ledger,
    );
    result.error = Some(error);
    result
}

#[allow(clippy::too_many_arguments)]
fn rejected_with_award(
    summary: &str,
    error: CommercialError,
    award_id: &str,
    supplier_id: &str,
    amount: i64,
    currency: &str,
    events: Vec<DomainEvent>,
    ledger: Vec<LedgerEntry>,
) -> SimulationOutcome {
    let mut result = outcome(
        SimulationStatus::Rejected,
        summary.to_string(),
        events,
        ledger,
    );
    result.award_id = Some(award_id.to_string());
    result.supplier_id = Some(supplier_id.to_string());
    result.amount_minor = Some(amount);
    result.currency = Some(currency.to_string());
    result.error = Some(error);
    result
}

fn add_days(at: &str, days: i64) -> Result<String, CommercialError> {
    let parsed = parse_instant(at).map_err(CommercialError::from)?;
    Ok((parsed + Duration::days(days)).to_rfc3339())
}

#[allow(clippy::too_many_arguments)]
fn request_approval(
    registry: &mut ApprovalRegistry,
    id: &str,
    action: Action,
    entity_type: &str,
    entity_id: &str,
    revision: u32,
    amount: Option<Money>,
    requester: &Actor,
    approver: &Actor,
    created_at: &str,
    expires_at: &str,
    rationale: &str,
) -> Result<Approval, CommercialError> {
    registry
        .request(NewApproval {
            id: id.to_string(),
            action,
            entity_type: entity_type.to_string(),
            entity_id: entity_id.to_string(),
            revision,
            amount,
            requester: requester.clone(),
            approver: approver.clone(),
            rationale: rationale.to_string(),
            evidence_refs: Vec::new(),
            created_at: created_at.to_string(),
            expires_at: expires_at.to_string(),
        })
        .map_err(CommercialError::from)
}

#[allow(clippy::too_many_arguments)]
fn auto_approval(
    registry: &mut ApprovalRegistry,
    action: Action,
    entity_type: &str,
    entity_id: &str,
    revision: u32,
    amount: Option<Money>,
    requester: &Actor,
    approver: &Actor,
    at: &str,
    rationale: &str,
) -> Result<String, CommercialError> {
    let id = format!("appr-{action}-{entity_id}-{revision}");
    let expires = add_days(at, 1)?;
    let approval = request_approval(
        registry,
        &id,
        action,
        entity_type,
        entity_id,
        revision,
        amount,
        requester,
        approver,
        at,
        &expires,
        rationale,
    )?;
    registry
        .decide(&id, &approver.id, true, Some(rationale), at)
        .map_err(CommercialError::from)?;
    Ok(approval.id)
}

fn commit(
    events: &mut Vec<DomainEvent>,
    ledger: &mut Vec<LedgerEntry>,
    result: Result<Option<DomainEvent>, CommercialError>,
    action: &str,
) -> Result<Option<DomainEvent>, CommercialError> {
    match result? {
        Some(event) => {
            ledger.push(LedgerEntry {
                seq: ledger.len() as u64 + 1,
                at: event.at.clone(),
                action: action.to_string(),
                entity_id: event.entity_id.clone(),
                detail: format!("{} -> {}", event.from, event.to),
            });
            events.push(event.clone());
            Ok(Some(event))
        }
        None => Ok(None),
    }
}

fn commit_events(
    events: &mut Vec<DomainEvent>,
    ledger: &mut Vec<LedgerEntry>,
    result: Result<Vec<DomainEvent>, CommercialError>,
    action: &str,
) -> Result<(), CommercialError> {
    for event in result? {
        ledger.push(LedgerEntry {
            seq: ledger.len() as u64 + 1,
            at: event.at.clone(),
            action: action.to_string(),
            entity_id: event.entity_id.clone(),
            detail: format!("{} -> {}", event.from, event.to),
        });
        events.push(event);
    }
    Ok(())
}

fn find_quote<'a>(quotes: &'a [Quotation], supplier_id: &str) -> Option<&'a Quotation> {
    quotes.iter().find(|quote| quote.supplier_id == supplier_id)
}

/// Deterministic end-to-end scenario runner. It builds the requirement/RFQ,
/// validates and advances quotations, runs any negotiation script, then
/// awards or rejects. Time, actors, and all facts come from the scenario; the
/// same input always produces identical events/ledger. A rejected or expired
/// award is still an outcome (with events/ledger), not a panic.
pub fn run_scenario(scenario: &SimulationScenario) -> SimulationOutcome {
    let mut events: Vec<DomainEvent> = Vec::new();
    let mut ledger: Vec<LedgerEntry> = Vec::new();
    let mut registry = ApprovalRegistry::new();

    macro_rules! step {
        ($result:expr, $action:literal) => {
            if let Err(err) = commit(&mut events, &mut ledger, $result, $action) {
                let mut result = outcome(
                    SimulationStatus::Failed,
                    format!("simulator failed: {err}"),
                    events,
                    ledger,
                );
                result.error = Some(err);
                return result;
            }
        };
    }

    macro_rules! step_many {
        ($result:expr, $action:literal) => {
            if let Err(err) = commit_events(&mut events, &mut ledger, $result, $action) {
                let mut result = outcome(
                    SimulationStatus::Failed,
                    format!("simulator failed: {err}"),
                    events,
                    ledger,
                );
                result.error = Some(err);
                return result;
            }
        };
    }

    let award_supplier = match &scenario.decision {
        AwardSimulation::Award { supplier_id, .. } => Some(supplier_id.as_str()),
        AwardSimulation::Reject { supplier_id, .. } => Some(supplier_id.as_str()),
    };

    let requirement_lines: Result<Vec<RfqLine>, CommercialError> = scenario
        .requirement
        .lines
        .iter()
        .map(|line| line.to_line(&scenario.requirement.currency))
        .collect();
    let mut requirement = match requirement_lines {
        Ok(lines) => match Requirement::new(
            scenario.requirement.id.clone(),
            scenario.requirement.title.clone(),
            &scenario.requirement.currency,
            lines,
            scenario.requirement.budget_minor,
            scenario.requirement.budget_basis,
        ) {
            Ok(requirement) => requirement,
            Err(err) => {
                return failed_result(
                    "simulator could not create requirement",
                    err,
                    events,
                    ledger,
                )
            }
        },
        Err(err) => {
            return failed_result(
                "simulator could not create requirement lines",
                err,
                events,
                ledger,
            )
        }
    };

    let specify_cmd = TransitionCmd::new(
        "sim:requirement:specify",
        scenario.buyer.clone(),
        scenario.now.clone(),
    );
    step!(requirement.specify(&specify_cmd), "requirement.specify");

    let release_id = match auto_approval(
        &mut registry,
        Action::ReleaseRequirement,
        "requirement",
        requirement.id(),
        requirement.revision(),
        None,
        &scenario.buyer,
        &scenario.approver,
        &scenario.now,
        "release requirement",
    ) {
        Ok(id) => id,
        Err(err) => {
            return failed_result(
                "simulator could not release requirement",
                err,
                events,
                ledger,
            )
        }
    };
    let release_cmd = TransitionCmd::new(
        "sim:requirement:release",
        scenario.buyer.clone(),
        scenario.now.clone(),
    )
    .with_approval(Some(release_id));
    step!(requirement.release(&release_cmd), "requirement.release");

    let rfq_lines: Result<Vec<RfqLine>, CommercialError> = scenario
        .rfq
        .lines
        .iter()
        .map(|line| line.to_line(&scenario.requirement.currency))
        .collect();
    let mut rfq = match rfq_lines {
        Ok(lines) => match Rfq::new(
            scenario.rfq.id.clone(),
            scenario.rfq.requirement_id.clone(),
            scenario.rfq.requirement_revision,
            scenario.rfq.title.clone(),
            lines,
            scenario.rfq.response_deadline.clone(),
        ) {
            Ok(rfq) => rfq,
            Err(err) => {
                return failed_result("simulator could not create RFQ", err, events, ledger)
            }
        },
        Err(err) => {
            return failed_result("simulator could not create RFQ lines", err, events, ledger)
        }
    };

    let publish_id = match auto_approval(
        &mut registry,
        Action::PublishRfq,
        "rfq",
        rfq.id(),
        rfq.revision(),
        None,
        &scenario.buyer,
        &scenario.approver,
        &scenario.now,
        "publish RFQ",
    ) {
        Ok(id) => id,
        Err(err) => return failed_result("simulator could not publish RFQ", err, events, ledger),
    };
    let publish_cmd = TransitionCmd::new(
        "sim:rfq:publish",
        scenario.buyer.clone(),
        scenario.now.clone(),
    )
    .with_approval(Some(publish_id));
    step!(
        rfq.publish(&publish_cmd, &registry, &scenario.now),
        "rfq.publish"
    );

    let mut quotes: Vec<Quotation> = Vec::new();

    for spec in &scenario.quotes {
        let lines: Result<Vec<QuotationLine>, CommercialError> = spec
            .lines
            .iter()
            .map(|line| line.to_line(&spec.currency))
            .collect();
        let lines = match lines {
            Ok(lines) => lines,
            Err(err) => {
                return failed_result(
                    "simulator could not create quotation lines",
                    err,
                    events,
                    ledger,
                )
            }
        };
        let totals = match QuoteTotals::new(spec.freight_minor, spec.tax_minor, spec.discount_minor)
        {
            Ok(totals) => totals,
            Err(err) => {
                return failed_result(
                    "simulator could not create quotation totals",
                    err,
                    events,
                    ledger,
                )
            }
        };
        let mut quote = match Quotation::new(
            spec.id.clone(),
            spec.rfq_id.clone(),
            spec.supplier_id.clone(),
            spec.revision,
            &spec.currency,
            lines,
            totals,
            &spec.incoterm,
            spec.valid_until.clone(),
        ) {
            Ok(quote) => quote,
            Err(err) => {
                return failed_result("simulator could not create quotation", err, events, ledger)
            }
        };

        if let Err(err) = compare_quote_to_rfq(&rfq, &quote) {
            return failed_result(
                &format!("quotation {} rejected by RFQ validation", spec.id),
                err,
                events,
                ledger,
            );
        }

        let submit_cmd = TransitionCmd::new(
            format!("sim:quote:{}:submit", spec.id),
            scenario.buyer.clone(),
            scenario.now.clone(),
        );
        step!(quote.submit(&submit_cmd), "quotation.submit");
        let receive_cmd = TransitionCmd::new(
            format!("sim:quote:{}:receive", spec.id),
            scenario.buyer.clone(),
            scenario.now.clone(),
        );
        step!(quote.receive(&receive_cmd), "quotation.receive");
        let review_cmd = TransitionCmd::new(
            format!("sim:quote:{}:review", spec.id),
            scenario.buyer.clone(),
            scenario.now.clone(),
        );
        step!(quote.begin_review(&review_cmd), "quotation.review");

        if award_supplier == Some(spec.supplier_id.as_str()) {
            let total = match quote.total_minor() {
                Ok(total) => total,
                Err(err) => {
                    return failed_result(
                        "simulator could not total quotation",
                        err,
                        events,
                        ledger,
                    )
                }
            };
            let amount = match Money::new(total, &spec.currency) {
                Ok(amount) => amount,
                Err(err) => {
                    return failed_result(
                        "simulator could not build quotation amount",
                        err.into(),
                        events,
                        ledger,
                    )
                }
            };
            let accept_id = match auto_approval(
                &mut registry,
                Action::AcceptQuotation,
                "quotation",
                quote.id(),
                quote.revision(),
                Some(amount),
                &scenario.buyer,
                &scenario.approver,
                &scenario.now,
                "accept quotation",
            ) {
                Ok(id) => id,
                Err(err) => {
                    return failed_result(
                        "simulator could not accept quotation",
                        err,
                        events,
                        ledger,
                    )
                }
            };
            let accept_cmd = TransitionCmd::new(
                format!("sim:quote:{}:accept", spec.id),
                scenario.buyer.clone(),
                scenario.now.clone(),
            )
            .with_approval(Some(accept_id));
            step!(
                quote.accept(&accept_cmd, &registry, &scenario.now),
                "quotation.accept"
            );
        }

        quotes.push(quote);
    }

    let close_cmd = TransitionCmd::new(
        "sim:rfq:close",
        scenario.buyer.clone(),
        scenario.now.clone(),
    );
    step!(rfq.close(&close_cmd), "rfq.close");
    let evaluate_cmd = TransitionCmd::new(
        "sim:rfq:evaluate",
        scenario.buyer.clone(),
        scenario.now.clone(),
    );
    step!(rfq.evaluate(&evaluate_cmd), "rfq.evaluate");

    let selected_quote = match award_supplier.and_then(|supplier| find_quote(&quotes, supplier)) {
        Some(quote) => quote,
        None => {
            return failed_result(
                "award supplier has no quotation",
                CommercialError::NotFound("award supplier quotation".to_string()),
                events,
                ledger,
            )
        }
    };

    if let Some(script) = &scenario.negotiation {
        if script.rfq_id != scenario.rfq.id {
            return failed_result(
                "negotiation script RFQ does not match the scenario RFQ",
                CommercialError::Validation("negotiation RFQ mismatch".to_string()),
                events,
                ledger,
            );
        }
        if let Some(supplier) = award_supplier {
            if script.supplier_id != supplier {
                return failed_result(
                    "negotiation script supplier does not match the award supplier",
                    CommercialError::Validation("negotiation supplier mismatch".to_string()),
                    events,
                    ledger,
                );
            }
        }

        let mut session = match NegotiationSession::new(
            script.session_id.clone(),
            script.rfq_id.clone(),
            script.supplier_id.clone(),
            scenario.mandate.clone(),
        ) {
            Ok(session) => session,
            Err(err) => {
                return failed_result(
                    "simulator could not create negotiation",
                    err,
                    events,
                    ledger,
                )
            }
        };
        let open_cmd = TransitionCmd::new(
            "sim:negotiation:open",
            scenario.buyer.clone(),
            scenario.now.clone(),
        );
        step_many!(session.open(&open_cmd), "negotiation.open");

        for (index, proposal) in script.rounds.iter().enumerate() {
            let propose_cmd = TransitionCmd::new(
                format!(
                    "sim:negotiation:{}:propose:{}",
                    script.session_id,
                    index + 1
                ),
                scenario.buyer.clone(),
                scenario.now.clone(),
            );
            step_many!(
                session.propose_round(&propose_cmd, proposal),
                "negotiation.round_proposed"
            );
            let respond_cmd = TransitionCmd::new(
                format!(
                    "sim:negotiation:{}:respond:{}",
                    script.session_id,
                    index + 1
                ),
                scenario.approver.clone(),
                scenario.now.clone(),
            );
            let respond_approved = script.conclude == NegotiationConclusion::Agreed;
            step_many!(
                session.respond_round(&respond_cmd, respond_approved, None),
                "negotiation.round_responded"
            );
        }
        let conclude_cmd = TransitionCmd::new(
            format!("sim:negotiation:{}:conclude", script.session_id),
            scenario.approver.clone(),
            scenario.now.clone(),
        );
        let agreed = script.conclude == NegotiationConclusion::Agreed;
        step_many!(
            session.conclude(&conclude_cmd, agreed, "simulated conclusion"),
            "negotiation.concluded"
        );

        if !agreed {
            return outcome(
                SimulationStatus::Rejected,
                "negotiation concluded failed; no award",
                events,
                ledger,
            );
        }

        let agreed_total = match session.agreed_total_minor() {
            Some(total) => total,
            None => {
                return failed_result(
                    "negotiation has no agreed total",
                    CommercialError::Validation("missing agreed total".to_string()),
                    events,
                    ledger,
                )
            }
        };
        let quote_total = match selected_quote.total_minor() {
            Ok(total) => total,
            Err(err) => {
                return failed_result("simulator could not total quotation", err, events, ledger)
            }
        };
        if agreed_total != quote_total {
            return failed_result(
                "negotiated total does not match the accepted quotation",
                CommercialError::AwardAmountMismatch {
                    award: agreed_total,
                    quotation: quote_total,
                },
                events,
                ledger,
            );
        }
    }

    let (quote, amount, currency) = match &scenario.decision {
        AwardSimulation::Award { .. } => {
            let amount = match selected_quote.total_minor() {
                Ok(total) => total,
                Err(err) => {
                    return failed_result(
                        "simulator could not total quotation",
                        err,
                        events,
                        ledger,
                    )
                }
            };
            (selected_quote, amount, selected_quote.currency.clone())
        }
        AwardSimulation::Reject { supplier_id, .. } => {
            let quote = match find_quote(&quotes, supplier_id) {
                Some(quote) => quote,
                None => {
                    return failed_result(
                        "rejection supplier has no quotation",
                        CommercialError::NotFound("rejection supplier quotation".to_string()),
                        events,
                        ledger,
                    )
                }
            };
            let amount = match quote.total_minor() {
                Ok(total) => total,
                Err(err) => {
                    return failed_result(
                        "simulator could not total quotation",
                        err,
                        events,
                        ledger,
                    )
                }
            };
            (quote, amount, quote.currency.clone())
        }
    };

    let award_id = format!("award-{}", scenario.rfq.id);
    let mut award = match Award::new(
        award_id.clone(),
        &scenario.rfq.id,
        requirement.id(),
        requirement.revision(),
        match &scenario.decision {
            AwardSimulation::Award { supplier_id, .. } => supplier_id.clone(),
            AwardSimulation::Reject { supplier_id, .. } => supplier_id.clone(),
        },
        quote.id(),
        amount,
        &currency,
        scenario.now.clone(),
    ) {
        Ok(award) => award,
        Err(err) => return failed_result("simulator could not create award", err, events, ledger),
    };

    match &scenario.decision {
        AwardSimulation::Reject { reason, .. } => {
            let reject_cmd = TransitionCmd::new(
                "sim:award:reject",
                scenario.buyer.clone(),
                scenario.now.clone(),
            );
            step!(award.reject(&reject_cmd, reason), "award.reject");
            let mut result = outcome(
                SimulationStatus::Rejected,
                format!("award rejected: {reason}"),
                events,
                ledger,
            );
            result.award_id = Some(award.id().to_string());
            result.supplier_id = Some(match &scenario.decision {
                AwardSimulation::Reject { supplier_id, .. } => supplier_id.clone(),
                AwardSimulation::Award { .. } => String::new(),
            });
            result.amount_minor = Some(amount);
            result.currency = Some(currency);
            result
        }
        AwardSimulation::Award { approval, .. } => {
            let mode = *approval;
            let approve_cmd = |key: &str, at: &str, approval_id: Option<String>| {
                TransitionCmd::new(key, scenario.buyer.clone(), at.to_string())
                    .with_approval(approval_id)
            };

            match mode {
                ApprovalMode::AutoApprove => {
                    let money = Money {
                        minor_units: amount,
                        currency: currency.to_string(),
                    };
                    let approval_id = match auto_approval(
                        &mut registry,
                        Action::AwardSupplier,
                        "award",
                        award.id(),
                        award.revision(),
                        Some(money),
                        &scenario.buyer,
                        &scenario.approver,
                        &scenario.now,
                        "approve award",
                    ) {
                        Ok(id) => id,
                        Err(err) => {
                            return failed_result(
                                "simulator could not approve award",
                                err,
                                events,
                                ledger,
                            )
                        }
                    };
                    let cmd = approve_cmd("sim:award:approve", &scenario.now, Some(approval_id));
                    step!(
                        award.approve(&cmd, &registry, quote, &scenario.mandate, &scenario.now),
                        "award.approve"
                    );
                }
                ApprovalMode::Deny => {
                    let id = format!("appr-award-deny-{}", award.id());
                    let expires = match add_days(&scenario.now, 1) {
                        Ok(expires) => expires,
                        Err(err) => {
                            return failed_result(
                                "simulator could not set approval expiry",
                                err,
                                events,
                                ledger,
                            )
                        }
                    };
                    let money = Money {
                        minor_units: amount,
                        currency: currency.to_string(),
                    };
                    if let Err(err) = request_approval(
                        &mut registry,
                        &id,
                        Action::AwardSupplier,
                        "award",
                        award.id(),
                        award.revision(),
                        Some(money),
                        &scenario.buyer,
                        &scenario.approver,
                        &scenario.now,
                        &expires,
                        "denied by policy",
                    ) {
                        return failed_result(
                            "simulator could not request award approval",
                            err,
                            events,
                            ledger,
                        );
                    }
                    if let Err(err) = registry.decide(
                        &id,
                        &scenario.approver.id,
                        false,
                        Some("denied"),
                        &scenario.now,
                    ) {
                        return failed_result(
                            "simulator could not record denial",
                            err.into(),
                            events,
                            ledger,
                        );
                    }
                    let cmd = approve_cmd("sim:award:approve", &scenario.now, Some(id));
                    match award.approve(&cmd, &registry, quote, &scenario.mandate, &scenario.now) {
                        Ok(_) => {
                            return failed_result(
                                "award was approved despite a denied approval",
                                CommercialError::Validation("unexpected approval".to_string()),
                                events,
                                ledger,
                            )
                        }
                        Err(err) => {
                            return rejected_with_award(
                                "award approval denied",
                                err,
                                award.id(),
                                match &scenario.decision {
                                    AwardSimulation::Award { supplier_id, .. } => {
                                        supplier_id.as_str()
                                    }
                                    AwardSimulation::Reject { .. } => "",
                                },
                                amount,
                                &currency,
                                events,
                                ledger,
                            )
                        }
                    }
                }
                ApprovalMode::Expire => {
                    let id = format!("appr-award-expire-{}", award.id());
                    let expires = match add_days(&scenario.now, 1) {
                        Ok(expires) => expires,
                        Err(err) => {
                            return failed_result(
                                "simulator could not set approval expiry",
                                err,
                                events,
                                ledger,
                            )
                        }
                    };
                    let later = match add_days(&scenario.now, 2) {
                        Ok(later) => later,
                        Err(err) => {
                            return failed_result(
                                "simulator could not set award attempt time",
                                err,
                                events,
                                ledger,
                            )
                        }
                    };
                    let money = Money {
                        minor_units: amount,
                        currency: currency.to_string(),
                    };
                    if let Err(err) = request_approval(
                        &mut registry,
                        &id,
                        Action::AwardSupplier,
                        "award",
                        award.id(),
                        award.revision(),
                        Some(money),
                        &scenario.buyer,
                        &scenario.approver,
                        &scenario.now,
                        &expires,
                        "approved before expiry",
                    ) {
                        return failed_result(
                            "simulator could not request award approval",
                            err,
                            events,
                            ledger,
                        );
                    }
                    if let Err(err) = registry.decide(
                        &id,
                        &scenario.approver.id,
                        true,
                        Some("approved before expiry"),
                        &scenario.now,
                    ) {
                        return failed_result(
                            "simulator could not record approval",
                            err.into(),
                            events,
                            ledger,
                        );
                    }
                    let cmd = approve_cmd("sim:award:approve:expired", &later, Some(id));
                    match award.approve(&cmd, &registry, quote, &scenario.mandate, &later) {
                        Ok(_) => {
                            return failed_result(
                                "award was approved despite expired approval",
                                CommercialError::Validation("unexpected approval".to_string()),
                                events,
                                ledger,
                            )
                        }
                        Err(err) => {
                            return rejected_with_award(
                                "award approval expired before decision",
                                err,
                                award.id(),
                                match &scenario.decision {
                                    AwardSimulation::Award { supplier_id, .. } => {
                                        supplier_id.as_str()
                                    }
                                    AwardSimulation::Reject { .. } => "",
                                },
                                amount,
                                &currency,
                                events,
                                ledger,
                            )
                        }
                    }
                }
                ApprovalMode::RequireExternal => {
                    let cmd = approve_cmd("sim:award:approve", &scenario.now, None);
                    match award.approve(&cmd, &registry, quote, &scenario.mandate, &scenario.now) {
                        Ok(_) => {
                            return failed_result(
                                "award was approved without an approval",
                                CommercialError::Validation("unexpected approval".to_string()),
                                events,
                                ledger,
                            )
                        }
                        Err(err) => {
                            return rejected_with_award(
                                "award approval required",
                                err,
                                award.id(),
                                match &scenario.decision {
                                    AwardSimulation::Award { supplier_id, .. } => {
                                        supplier_id.as_str()
                                    }
                                    AwardSimulation::Reject { .. } => "",
                                },
                                amount,
                                &currency,
                                events,
                                ledger,
                            )
                        }
                    }
                }
            }

            let requirement_cmd = TransitionCmd::new(
                "sim:requirement:award",
                scenario.buyer.clone(),
                scenario.now.clone(),
            );
            step!(
                requirement.mark_awarded(&requirement_cmd, &award),
                "requirement.awarded"
            );
            let rfq_cmd = TransitionCmd::new(
                "sim:rfq:award",
                scenario.buyer.clone(),
                scenario.now.clone(),
            );
            step!(rfq.mark_awarded(&rfq_cmd, &award), "rfq.awarded");

            let mut result = outcome(
                SimulationStatus::Awarded,
                format!(
                    "awarded {} for {amount} {currency}",
                    match &scenario.decision {
                        AwardSimulation::Award { supplier_id, .. } => supplier_id.as_str(),
                        AwardSimulation::Reject { .. } => "",
                    }
                ),
                events,
                ledger,
            );
            result.award_id = Some(award.id().to_string());
            result.supplier_id = Some(match &scenario.decision {
                AwardSimulation::Award { supplier_id, .. } => supplier_id.clone(),
                AwardSimulation::Reject { .. } => String::new(),
            });
            result.amount_minor = Some(amount);
            result.currency = Some(currency);
            result
        }
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::Role;

    const NOW: &str = "2026-03-01T10:00:00Z";
    const LATER: &str = "2026-03-03T10:00:00Z";

    fn buyer() -> Actor {
        Actor::human("buyer-1", Role::Buyer)
    }

    fn approver() -> Actor {
        Actor::human("proc-1", Role::ProcurementManager)
    }

    fn supplier_actor() -> Actor {
        Actor::agent("supplier-agent", Role::Supplier)
    }

    fn rfq_lines() -> Vec<RfqLine> {
        vec![
            RfqLine::new("L1", "Brackets", 100, "EA", Some(1_000), "USD").unwrap(),
            RfqLine::new("L2", "Fasteners", 50, "EA", Some(2_000), "USD").unwrap(),
        ]
    }

    fn quotation_lines() -> Vec<QuotationLine> {
        vec![
            QuotationLine::new("L1", "Brackets", 100, "EA", 1_000, "USD").unwrap(),
            QuotationLine::new("L2", "Fasteners", 50, "EA", 2_000, "USD").unwrap(),
        ]
    }

    fn totals() -> QuoteTotals {
        QuoteTotals::new(5_000, 10_000, 2_000).unwrap()
    }

    fn mandate() -> NegotiationMandate {
        NegotiationMandate::new(250_000, 200_000, "USD", vec!["FOB".to_string()], Some(60)).unwrap()
    }

    fn proposal(total: i64) -> RoundProposal {
        RoundProposal {
            proposed_by: "buyer-1".to_string(),
            total_minor: total,
            currency: "USD".to_string(),
            incoterm: "FOB".to_string(),
            lead_time_days: 30,
            rationale: "simulated counter".to_string(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn approve(
        registry: &mut ApprovalRegistry,
        id: &str,
        action: Action,
        entity_id: &str,
        revision: u32,
        amount: Option<Money>,
        expires_at: &str,
        at: &str,
    ) -> Approval {
        registry
            .request(NewApproval {
                id: id.to_string(),
                action,
                entity_type: "test".to_string(),
                entity_id: entity_id.to_string(),
                revision,
                amount,
                requester: buyer(),
                approver: approver(),
                rationale: "test approval".to_string(),
                evidence_refs: Vec::new(),
                created_at: at.to_string(),
                expires_at: expires_at.to_string(),
            })
            .unwrap();
        registry
            .decide(id, &approver().id, true, Some("test"), at)
            .unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn deny(
        registry: &mut ApprovalRegistry,
        id: &str,
        action: Action,
        entity_id: &str,
        revision: u32,
        amount: Option<Money>,
        expires_at: &str,
        at: &str,
    ) -> Approval {
        registry
            .request(NewApproval {
                id: id.to_string(),
                action,
                entity_type: "test".to_string(),
                entity_id: entity_id.to_string(),
                revision,
                amount,
                requester: buyer(),
                approver: approver(),
                rationale: "test denial".to_string(),
                evidence_refs: Vec::new(),
                created_at: at.to_string(),
                expires_at: expires_at.to_string(),
            })
            .unwrap();
        registry
            .decide(id, &approver().id, false, Some("denied"), at)
            .unwrap()
    }

    fn accepted_quote_with(
        registry: &mut ApprovalRegistry,
        freight: i64,
        tax: i64,
        discount: i64,
        valid_until: &str,
        at: &str,
    ) -> Quotation {
        let mut quote = Quotation::new(
            "quote-1",
            "rfq-1",
            "sup-1",
            1,
            "USD",
            quotation_lines(),
            QuoteTotals::new(freight, tax, discount).unwrap(),
            "FOB",
            valid_until,
        )
        .unwrap();
        quote
            .submit(&TransitionCmd::new("quote-submit", supplier_actor(), at))
            .unwrap();
        quote
            .receive(&TransitionCmd::new("quote-receive", buyer(), at))
            .unwrap();
        quote
            .begin_review(&TransitionCmd::new("quote-review", buyer(), at))
            .unwrap();
        let total = quote.total_minor().unwrap();
        let amount = Money::new(total, "USD").unwrap();
        let expires = add_days(at, 1).unwrap();
        let approval = approve(
            registry,
            "quote-approval",
            Action::AcceptQuotation,
            quote.id(),
            quote.revision(),
            Some(amount),
            &expires,
            at,
        );
        quote
            .accept(
                &TransitionCmd::new("quote-accept", buyer(), at).with_approval(Some(approval.id)),
                registry,
                at,
            )
            .unwrap();
        quote
    }

    fn accepted_quote(registry: &mut ApprovalRegistry) -> Quotation {
        accepted_quote_with(registry, 5_000, 10_000, 2_000, "2026-12-31", NOW)
    }

    fn reviewed_quote() -> Quotation {
        let mut quote = Quotation::new(
            "quote-1",
            "rfq-1",
            "sup-1",
            1,
            "USD",
            quotation_lines(),
            totals(),
            "FOB",
            "2026-12-31",
        )
        .unwrap();
        quote
            .submit(&TransitionCmd::new("quote-submit", supplier_actor(), NOW))
            .unwrap();
        quote
            .receive(&TransitionCmd::new("quote-receive", buyer(), NOW))
            .unwrap();
        quote
            .begin_review(&TransitionCmd::new("quote-review", buyer(), NOW))
            .unwrap();
        quote
    }

    struct AwardFixture {
        quote: Quotation,
        mandate: NegotiationMandate,
        registry: ApprovalRegistry,
        award: Award,
    }

    fn award_fixture() -> AwardFixture {
        let mut registry = ApprovalRegistry::new();
        let quote = accepted_quote(&mut registry);
        let mandate = mandate();
        let award = Award::new(
            "award-1",
            "rfq-1",
            "req-1",
            1,
            "sup-1",
            "quote-1",
            quote.total_minor().unwrap(),
            "USD",
            NOW,
        )
        .unwrap();
        AwardFixture {
            quote,
            mandate,
            registry,
            award,
        }
    }

    fn award_cmd(key: &str, approval_id: Option<&str>) -> TransitionCmd {
        TransitionCmd::new(key, buyer(), NOW).with_approval(approval_id.map(str::to_string))
    }

    fn award_approval(
        fixture: &mut AwardFixture,
        id: &str,
        expires_at: &str,
        at: &str,
    ) -> Approval {
        approve(
            &mut fixture.registry,
            id,
            Action::AwardSupplier,
            fixture.award.id(),
            fixture.award.revision(),
            Some(Money::new(fixture.award.amount_minor, "USD").unwrap()),
            expires_at,
            at,
        )
    }

    fn approve_award(
        fixture: &mut AwardFixture,
        key: &str,
        approval: &Approval,
        at: &str,
    ) -> Result<Option<DomainEvent>, CommercialError> {
        fixture.award.approve(
            &award_cmd(key, Some(&approval.id)),
            &fixture.registry,
            &fixture.quote,
            &fixture.mandate,
            at,
        )
    }

    // ---- quote vs RFQ

    #[test]
    fn quote_matching_rfq_passes_and_totals_reconcile() {
        let comparison = compare_quote_to_rfq(
            &Rfq::new("rfq-1", "req-1", 1, "RFQ", rfq_lines(), "2026-03-15").unwrap(),
            &Quotation::new(
                "quote-1",
                "rfq-1",
                "sup-1",
                1,
                "USD",
                quotation_lines(),
                totals(),
                "FOB",
                "2026-12-31",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(comparison.lines.len(), 2);
        assert_eq!(comparison.quote_subtotal_minor, 200_000);
        assert_eq!(comparison.quote_total_minor, 213_000);
        assert_eq!(comparison.subtotal_delta_minor, Some(0));
        assert_eq!(comparison.total_delta_minor, Some(13_000));
        assert_eq!(comparison.lines[0].extended_delta_minor, Some(0));
        assert_eq!(comparison.lines[1].extended_delta_minor, Some(0));
    }

    #[test]
    fn quote_with_unknown_line_is_rejected() {
        let mut lines = quotation_lines();
        lines.push(QuotationLine::new("L9", "Unknown", 1, "EA", 100, "USD").unwrap());
        let error = compare_quote_to_rfq(
            &Rfq::new("rfq-1", "req-1", 1, "RFQ", rfq_lines(), "2026-03-15").unwrap(),
            &Quotation::new(
                "quote-1",
                "rfq-1",
                "sup-1",
                1,
                "USD",
                lines,
                totals(),
                "FOB",
                "2026-12-31",
            )
            .unwrap(),
        )
        .unwrap_err();
        assert!(
            matches!(error, CommercialError::UnknownQuoteLine { ref line_id } if line_id == "L9")
        );
    }

    #[test]
    fn quote_missing_rfq_line_is_rejected() {
        let lines = vec![quotation_lines()[0].clone()];
        let error = compare_quote_to_rfq(
            &Rfq::new("rfq-1", "req-1", 1, "RFQ", rfq_lines(), "2026-03-15").unwrap(),
            &Quotation::new(
                "quote-1",
                "rfq-1",
                "sup-1",
                1,
                "USD",
                lines,
                totals(),
                "FOB",
                "2026-12-31",
            )
            .unwrap(),
        )
        .unwrap_err();
        assert!(
            matches!(error, CommercialError::MissingQuoteLine { ref line_id } if line_id == "L2")
        );
    }

    #[test]
    fn quote_quantity_mismatch_is_rejected() {
        let mut lines = quotation_lines();
        lines[0].quantity = 99;
        let error = compare_quote_to_rfq(
            &Rfq::new("rfq-1", "req-1", 1, "RFQ", rfq_lines(), "2026-03-15").unwrap(),
            &Quotation::new(
                "quote-1",
                "rfq-1",
                "sup-1",
                1,
                "USD",
                lines,
                totals(),
                "FOB",
                "2026-12-31",
            )
            .unwrap(),
        )
        .unwrap_err();
        assert!(
            matches!(error, CommercialError::QuantityMismatch { ref line_id, rfq: 100, quote: 99 } if line_id == "L1")
        );
    }

    #[test]
    fn quote_currency_mismatch_is_rejected() {
        let mut lines = quotation_lines();
        for line in &mut lines {
            line.currency = "EUR".to_string();
        }
        let error = compare_quote_to_rfq(
            &Rfq::new("rfq-1", "req-1", 1, "RFQ", rfq_lines(), "2026-03-15").unwrap(),
            &Quotation::new(
                "quote-1",
                "rfq-1",
                "sup-1",
                1,
                "EUR",
                lines,
                totals(),
                "FOB",
                "2026-12-31",
            )
            .unwrap(),
        )
        .unwrap_err();
        assert!(matches!(error, CommercialError::CurrencyMismatch { .. }));
    }

    #[test]
    fn quote_line_above_reference_is_rejected() {
        let mut lines = quotation_lines();
        lines[0].unit_price_minor = 1_500;
        let error = compare_quote_to_rfq(
            &Rfq::new("rfq-1", "req-1", 1, "RFQ", rfq_lines(), "2026-03-15").unwrap(),
            &Quotation::new(
                "quote-1",
                "rfq-1",
                "sup-1",
                1,
                "USD",
                lines,
                totals(),
                "FOB",
                "2026-12-31",
            )
            .unwrap(),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            CommercialError::QuoteLineAboveReference { ref line_id, reference: 1_000, quoted: 1_500 } if line_id == "L1"
        ));
    }

    #[test]
    fn quote_with_duplicate_line_id_is_rejected() {
        let mut lines = quotation_lines();
        lines.push(quotation_lines()[0].clone());
        let error = compare_quote_to_rfq(
            &Rfq::new("rfq-1", "req-1", 1, "RFQ", rfq_lines(), "2026-03-15").unwrap(),
            &Quotation::new(
                "quote-1",
                "rfq-1",
                "sup-1",
                1,
                "USD",
                lines,
                totals(),
                "FOB",
                "2026-12-31",
            )
            .unwrap(),
        )
        .unwrap_err();
        assert!(
            matches!(error, CommercialError::DuplicateLineId { ref line_id } if line_id == "L1")
        );
    }

    #[test]
    fn quote_total_overflow_is_rejected() {
        let huge = 1_000_000_000_000_000_000_i64;
        let rfq = Rfq::new(
            "rfq-1",
            "req-1",
            1,
            "RFQ",
            vec![RfqLine::new("L1", "Brackets", huge, "EA", Some(i64::MAX / 4), "USD").unwrap()],
            "2026-03-15",
        )
        .unwrap();
        let quote = Quotation::new(
            "quote-1",
            "rfq-1",
            "sup-1",
            1,
            "USD",
            vec![QuotationLine::new("L1", "Brackets", huge, "EA", 1, "USD").unwrap()],
            QuoteTotals::new(0, 0, 0).unwrap(),
            "FOB",
            "2026-12-31",
        )
        .unwrap();
        let error = compare_quote_to_rfq(&rfq, &quote).unwrap_err();
        assert!(matches!(error, CommercialError::TotalsOverflow(_)));
    }

    #[test]
    fn quote_discount_exceeding_total_is_rejected() {
        let error = Quotation::new(
            "quote-1",
            "rfq-1",
            "sup-1",
            1,
            "USD",
            quotation_lines(),
            QuoteTotals::new(0, 0, 200_001).unwrap(),
            "FOB",
            "2026-12-31",
        )
        .unwrap_err();
        assert!(matches!(error, CommercialError::DiscountExceedsTotal(_)));
    }

    // ---- negotiation

    fn opened_negotiation() -> NegotiationSession {
        let mut session = NegotiationSession::new("neg-1", "rfq-1", "sup-1", mandate()).unwrap();
        session
            .open(&TransitionCmd::new("neg-open", buyer(), NOW))
            .unwrap();
        session
    }

    #[test]
    fn negotiation_round_within_mandate_can_be_agreed_and_concluded() {
        let mut session = opened_negotiation();
        let events = session
            .propose_round(
                &TransitionCmd::new("neg-propose-1", buyer(), NOW),
                &proposal(213_000),
            )
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(session.status(), NegotiationStatus::RoundProposed);
        assert_eq!(session.rounds.len(), 1);
        assert_eq!(session.rounds[0].status, NegotiationRoundStatus::Proposed);

        let events = session
            .respond_round(
                &TransitionCmd::new("neg-respond-1", approver(), NOW),
                true,
                Some("round-approval-1".to_string()),
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(session.status(), NegotiationStatus::RoundAgreed);
        assert_eq!(session.agreed_total_minor(), Some(213_000));
        assert_eq!(
            session.rounds[0].approval_id.as_deref(),
            Some("round-approval-1")
        );

        let events = session
            .conclude(
                &TransitionCmd::new("neg-conclude-1", approver(), NOW),
                true,
                "agreed at mandate",
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(session.status(), NegotiationStatus::ConcludedAgreed);
        assert_eq!(session.conclusion, Some(NegotiationConclusion::Agreed));
        assert_eq!(
            session.conclusion_note.as_deref(),
            Some("agreed at mandate")
        );
    }

    #[test]
    fn negotiation_round_above_ceiling_is_outside_mandate_and_does_not_mutate() {
        let mut session = opened_negotiation();
        let before = session.status();
        let error = session
            .propose_round(
                &TransitionCmd::new("neg-propose-high", buyer(), NOW),
                &proposal(250_001),
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::OutsideMandate { .. }));
        assert_eq!(session.status(), before);
        assert!(session.rounds.is_empty());
    }

    #[test]
    fn negotiation_round_below_floor_is_outside_mandate() {
        let mut session = opened_negotiation();
        let error = session
            .propose_round(
                &TransitionCmd::new("neg-propose-low", buyer(), NOW),
                &proposal(199_999),
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::OutsideMandate { .. }));
        assert!(session.rounds.is_empty());
    }

    #[test]
    fn negotiation_round_outside_terms_is_rejected() {
        let mut session = opened_negotiation();
        let mut high_lead = proposal(213_000);
        high_lead.lead_time_days = 61;
        let error = session
            .propose_round(
                &TransitionCmd::new("neg-propose-lead", buyer(), NOW),
                &high_lead,
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::OutsideMandateTerms { .. }));

        let mut incoterm = proposal(213_000);
        incoterm.incoterm = "CIF".to_string();
        let error = session
            .propose_round(
                &TransitionCmd::new("neg-propose-cif", buyer(), NOW),
                &incoterm,
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::OutsideMandateTerms { .. }));
        assert!(session.rounds.is_empty());
    }

    #[test]
    fn negotiation_invalid_transition_is_rejected() {
        let mut session = opened_negotiation();
        session
            .propose_round(
                &TransitionCmd::new("neg-propose-1", buyer(), NOW),
                &proposal(213_000),
            )
            .unwrap();
        let error = session
            .propose_round(
                &TransitionCmd::new("neg-propose-2", buyer(), NOW),
                &proposal(213_000),
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::InvalidTransition { .. }));

        let mut fresh = opened_negotiation();
        let error = fresh
            .conclude(
                &TransitionCmd::new("neg-conclude", approver(), NOW),
                true,
                "too early",
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::InvalidTransition { .. }));
    }

    #[test]
    fn negotiation_round_rejection_concludes_failed() {
        let mut session = opened_negotiation();
        session
            .propose_round(
                &TransitionCmd::new("neg-propose-1", buyer(), NOW),
                &proposal(213_000),
            )
            .unwrap();
        session
            .respond_round(
                &TransitionCmd::new("neg-reject-1", approver(), NOW),
                false,
                None,
            )
            .unwrap();
        assert_eq!(session.status(), NegotiationStatus::RoundRejected);
        session
            .conclude(
                &TransitionCmd::new("neg-conclude-1", approver(), NOW),
                false,
                "no viable path",
            )
            .unwrap();
        assert_eq!(session.status(), NegotiationStatus::ConcludedFailed);
        assert_eq!(session.conclusion, Some(NegotiationConclusion::Failed));
        assert_eq!(session.agreed_total_minor(), None);
    }

    // ---- award/approval enforcement

    #[test]
    fn award_requires_approval_and_does_not_change_state() {
        let mut fixture = award_fixture();
        let error = fixture
            .award
            .approve(
                &award_cmd("award-missing", None),
                &fixture.registry,
                &fixture.quote,
                &fixture.mandate,
                NOW,
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::ApprovalRequired(_)));
        assert_eq!(fixture.award.status(), AwardStatus::PendingApproval);
        assert!(fixture.award.approval_id.is_none());
    }

    #[test]
    fn award_with_denied_approval_is_rejected() {
        let mut fixture = award_fixture();
        let approval = deny(
            &mut fixture.registry,
            "award-denied",
            Action::AwardSupplier,
            fixture.award.id(),
            fixture.award.revision(),
            Some(Money::new(213_000, "USD").unwrap()),
            "2026-03-02T00:00:00Z",
            NOW,
        );
        let error = approve_award(&mut fixture, "award-deny-attempt", &approval, NOW).unwrap_err();
        assert!(matches!(error, CommercialError::ApprovalDenied(_)));
        assert_eq!(fixture.award.status(), AwardStatus::PendingApproval);
    }

    #[test]
    fn award_with_expired_approval_is_rejected() {
        let mut fixture = award_fixture();
        let approval = approve(
            &mut fixture.registry,
            "award-expired",
            Action::AwardSupplier,
            fixture.award.id(),
            fixture.award.revision(),
            Some(Money::new(213_000, "USD").unwrap()),
            "2026-03-02T00:00:00Z",
            NOW,
        );
        let error =
            approve_award(&mut fixture, "award-expired-attempt", &approval, LATER).unwrap_err();
        assert!(matches!(error, CommercialError::ApprovalExpired(_)));
        assert_eq!(fixture.award.status(), AwardStatus::PendingApproval);
    }

    #[test]
    fn award_accepts_valid_approval_and_duplicate_command_is_noop() {
        let mut fixture = award_fixture();
        let approval = award_approval(&mut fixture, "award-approval", "2026-03-02T00:00:00Z", NOW);
        let cmd = award_cmd("award-approve", Some(&approval.id));
        let event = fixture
            .award
            .approve(
                &cmd,
                &fixture.registry,
                &fixture.quote,
                &fixture.mandate,
                NOW,
            )
            .unwrap()
            .expect("event");
        assert_eq!(event.to, "approved");
        assert_eq!(fixture.award.status(), AwardStatus::Approved);
        assert_eq!(
            fixture.award.approval_id.as_deref(),
            Some(approval.id.as_str())
        );

        let replay = approve_award(&mut fixture, "award-approve", &approval, NOW).unwrap();
        assert!(replay.is_none());
        assert_eq!(fixture.award.history().len(), 1);
    }

    #[test]
    fn award_above_ceiling_is_rejected_before_state_change() {
        let mut registry = ApprovalRegistry::new();
        // 200,000 subtotal + 40,001 freight + 10,000 tax = 250,001.
        let quote = accepted_quote_with(&mut registry, 40_001, 10_000, 0, "2026-12-31", NOW);
        let mandate =
            NegotiationMandate::new(250_000, 200_000, "USD", vec!["FOB".to_string()], Some(60))
                .unwrap();
        let mut award = Award::new(
            "award-1", "rfq-1", "req-1", 1, "sup-1", "quote-1", 250_001, "USD", NOW,
        )
        .unwrap();
        let approval = approve(
            &mut registry,
            "award-approval",
            Action::AwardSupplier,
            award.id(),
            award.revision(),
            Some(Money::new(250_001, "USD").unwrap()),
            "2026-03-02T00:00:00Z",
            NOW,
        );
        let error = award
            .approve(
                &award_cmd("award-over", Some(&approval.id)),
                &registry,
                &quote,
                &mandate,
                NOW,
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::AwardOverCeiling { .. }));
        assert_eq!(award.status(), AwardStatus::PendingApproval);
    }

    #[test]
    fn award_below_floor_is_rejected() {
        let mut registry = ApprovalRegistry::new();
        // 200,000 subtotal + 5,000 freight + 10,000 tax - 20,001 discount.
        let quote = accepted_quote_with(&mut registry, 5_000, 10_000, 20_001, "2026-12-31", NOW);
        let mandate = mandate();
        let mut award = Award::new(
            "award-1",
            "rfq-1",
            "req-1",
            1,
            "sup-1",
            "quote-1",
            quote.total_minor().unwrap(),
            "USD",
            NOW,
        )
        .unwrap();
        let approval = approve(
            &mut registry,
            "award-approval",
            Action::AwardSupplier,
            award.id(),
            award.revision(),
            Some(Money::new(199_999, "USD").unwrap()),
            "2026-03-02T00:00:00Z",
            NOW,
        );
        let error = award
            .approve(
                &award_cmd("award-below", Some(&approval.id)),
                &registry,
                &quote,
                &mandate,
                NOW,
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::AwardBelowFloor { .. }));
        assert_eq!(award.status(), AwardStatus::PendingApproval);
    }

    #[test]
    fn award_amount_must_match_accepted_quotation() {
        let mut fixture = award_fixture();
        let mut mismatch = fixture.award.clone();
        mismatch.amount_minor = 213_001;
        let approval = approve(
            &mut fixture.registry,
            "award-approval",
            Action::AwardSupplier,
            mismatch.id(),
            mismatch.revision(),
            Some(Money::new(213_001, "USD").unwrap()),
            "2026-03-02T00:00:00Z",
            NOW,
        );
        let error = mismatch
            .approve(
                &award_cmd("award-mismatch", Some(&approval.id)),
                &fixture.registry,
                &fixture.quote,
                &fixture.mandate,
                NOW,
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::AwardAmountMismatch { .. }));
        assert_eq!(mismatch.status(), AwardStatus::PendingApproval);
    }

    #[test]
    fn award_requires_accepted_quotation() {
        let mut registry = ApprovalRegistry::new();
        let quote = reviewed_quote();
        let mandate = mandate();
        let mut award = Award::new(
            "award-1",
            "rfq-1",
            "req-1",
            1,
            "sup-1",
            "quote-1",
            quote.total_minor().unwrap(),
            "USD",
            NOW,
        )
        .unwrap();
        let approval = approve(
            &mut registry,
            "award-approval",
            Action::AwardSupplier,
            award.id(),
            award.revision(),
            Some(Money::new(213_000, "USD").unwrap()),
            "2026-03-02T00:00:00Z",
            NOW,
        );
        let error = award
            .approve(
                &award_cmd("award-unaccepted", Some(&approval.id)),
                &registry,
                &quote,
                &mandate,
                NOW,
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::QuoteNotAccepted { .. }));
        assert_eq!(award.status(), AwardStatus::PendingApproval);
    }

    #[test]
    fn award_rejects_expired_quotation() {
        let mut registry = ApprovalRegistry::new();
        let quote = accepted_quote_with(
            &mut registry,
            5_000,
            10_000,
            2_000,
            "2026-02-28",
            "2026-02-20T00:00:00Z",
        );
        let mandate = mandate();
        let mut award = Award::new(
            "award-1",
            "rfq-1",
            "req-1",
            1,
            "sup-1",
            "quote-1",
            quote.total_minor().unwrap(),
            "USD",
            NOW,
        )
        .unwrap();
        let approval = approve(
            &mut registry,
            "award-approval",
            Action::AwardSupplier,
            award.id(),
            award.revision(),
            Some(Money::new(213_000, "USD").unwrap()),
            "2026-03-02T00:00:00Z",
            NOW,
        );
        let error = award
            .approve(
                &award_cmd("award-expired-quote", Some(&approval.id)),
                &registry,
                &quote,
                &mandate,
                NOW,
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::QuoteExpired { .. }));
        assert_eq!(award.status(), AwardStatus::PendingApproval);
    }

    #[test]
    fn award_cannot_transition_from_approved_or_rejected_state() {
        let mut fixture = award_fixture();
        let approval = award_approval(&mut fixture, "award-approval", "2026-03-02T00:00:00Z", NOW);
        approve_award(&mut fixture, "award-approve", &approval, NOW).unwrap();
        let error = approve_award(&mut fixture, "award-approve-other", &approval, NOW).unwrap_err();
        assert!(matches!(error, CommercialError::InvalidTransition { .. }));
        let error = fixture
            .award
            .reject(&award_cmd("award-reject-after", None), "late")
            .unwrap_err();
        assert!(matches!(error, CommercialError::InvalidTransition { .. }));
    }

    #[test]
    fn award_rejection_is_recorded_and_replays() {
        let mut fixture = award_fixture();
        let cmd = award_cmd("award-reject", None);
        let event = fixture
            .award
            .reject(&cmd, "budget changed")
            .unwrap()
            .expect("event");
        assert_eq!(event.to, "rejected");
        assert_eq!(fixture.award.status(), AwardStatus::Rejected);
        assert_eq!(
            fixture.award.decision_note.as_deref(),
            Some("budget changed")
        );
        assert!(fixture.award.reject(&cmd, "again").unwrap().is_none());
        assert_eq!(fixture.award.history().len(), 1);
    }

    #[test]
    fn quotation_accept_outside_review_is_rejected() {
        let mut registry = ApprovalRegistry::new();
        let mut quote = Quotation::new(
            "quote-1",
            "rfq-1",
            "sup-1",
            1,
            "USD",
            quotation_lines(),
            totals(),
            "FOB",
            "2026-12-31",
        )
        .unwrap();
        let amount = Money::new(213_000, "USD").unwrap();
        let approval = approve(
            &mut registry,
            "quote-approval",
            Action::AcceptQuotation,
            quote.id(),
            quote.revision(),
            Some(amount),
            "2026-03-02T00:00:00Z",
            NOW,
        );
        let error = quote
            .accept(
                &TransitionCmd::new("quote-accept", buyer(), NOW).with_approval(Some(approval.id)),
                &registry,
                NOW,
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::InvalidTransition { .. }));
        assert_eq!(quote.status(), QuotationStatus::Draft);
    }

    #[test]
    fn duplicate_idempotency_key_for_a_different_transition_conflicts() {
        let mut registry = ApprovalRegistry::new();
        let mut requirement = Requirement::new(
            "req-1",
            "Brackets",
            "USD",
            rfq_lines(),
            Some(300_000),
            BudgetBasis::Ceiling,
        )
        .unwrap();
        requirement
            .specify(&TransitionCmd::new("shared-key", buyer(), NOW))
            .unwrap();
        let approval = approve(
            &mut registry,
            "release-approval",
            Action::ReleaseRequirement,
            requirement.id(),
            requirement.revision(),
            None,
            "2026-03-02T00:00:00Z",
            NOW,
        );
        let error = requirement
            .release(
                &TransitionCmd::new("shared-key", buyer(), NOW).with_approval(Some(approval.id)),
            )
            .unwrap_err();
        assert!(matches!(error, CommercialError::Conflict(_)));
        assert_eq!(requirement.status(), RequirementStatus::Specified);
    }

    // ---- visibility

    #[test]
    fn inferred_data_cannot_be_public() {
        let error =
            resolve_commercial_visibility(Visibility::Public, true, false, true).unwrap_err();
        assert!(matches!(error, CommercialError::InferredNotPublic));
    }

    #[test]
    fn contact_data_is_capped_out_of_public() {
        let error =
            resolve_commercial_visibility(Visibility::Public, false, true, true).unwrap_err();
        assert!(matches!(error, CommercialError::ContactVisibilityCap));
    }

    #[test]
    fn shared_requires_counterparty_scope() {
        let error =
            resolve_commercial_visibility(Visibility::Shared, false, false, false).unwrap_err();
        assert!(matches!(
            error,
            CommercialError::SharedRequiresCounterpartyScope
        ));
    }

    #[test]
    fn private_and_scoped_shared_are_allowed() {
        assert_eq!(
            resolve_commercial_visibility(Visibility::Private, true, true, false).unwrap(),
            Visibility::Private
        );
        assert_eq!(
            resolve_commercial_visibility(Visibility::Shared, false, true, true).unwrap(),
            Visibility::Shared
        );
        assert_eq!(
            resolve_commercial_visibility(Visibility::Public, false, false, false).unwrap(),
            Visibility::Public
        );
    }

    // ---- simulator

    fn base_scenario() -> SimulationScenario {
        let lines = vec![
            RfqLineSpec::new("L1", "Brackets", 100, "EA", Some(1_000)),
            RfqLineSpec::new("L2", "Fasteners", 50, "EA", Some(2_000)),
        ];
        let quote_lines = vec![
            QuotationLineSpec::new("L1", "Brackets", 100, "EA", 1_000),
            QuotationLineSpec::new("L2", "Fasteners", 50, "EA", 2_000),
        ];
        SimulationScenario {
            now: NOW.to_string(),
            buyer: buyer(),
            approver: approver(),
            requirement: RequirementSpec {
                id: "req-1".to_string(),
                title: "Brackets".to_string(),
                revision: 1,
                currency: "USD".to_string(),
                lines: lines.clone(),
                budget_minor: Some(300_000),
                budget_basis: BudgetBasis::Ceiling,
            },
            rfq: RfqSpec {
                id: "rfq-1".to_string(),
                requirement_id: "req-1".to_string(),
                requirement_revision: 1,
                title: "Brackets RFQ".to_string(),
                lines,
                response_deadline: "2026-03-15".to_string(),
            },
            quotes: vec![QuotationSpec {
                id: "quote-1".to_string(),
                rfq_id: "rfq-1".to_string(),
                supplier_id: "sup-1".to_string(),
                revision: 1,
                currency: "USD".to_string(),
                lines: quote_lines,
                freight_minor: 5_000,
                tax_minor: 10_000,
                discount_minor: 2_000,
                incoterm: "FOB".to_string(),
                valid_until: "2026-12-31".to_string(),
            }],
            negotiation: None,
            mandate: mandate(),
            decision: AwardSimulation::Award {
                supplier_id: "sup-1".to_string(),
                approval: ApprovalMode::AutoApprove,
            },
        }
    }

    #[test]
    fn simulator_happy_path_awards_and_records_events() {
        let outcome = run_scenario(&base_scenario());
        assert_eq!(
            outcome.status,
            SimulationStatus::Awarded,
            "summary={} error={:?}",
            outcome.summary,
            outcome.error
        );
        assert_eq!(outcome.award_id.as_deref(), Some("award-rfq-1"));
        assert_eq!(outcome.supplier_id.as_deref(), Some("sup-1"));
        assert_eq!(outcome.amount_minor, Some(213_000));
        assert_eq!(outcome.currency.as_deref(), Some("USD"));
        assert!(outcome.error.is_none());
        assert!(!outcome.events.is_empty());
        assert_eq!(outcome.ledger.len(), outcome.events.len());
        assert!(outcome
            .events
            .iter()
            .any(|event| event.to == "awarded" && event.entity_type == "requirement"));
        assert!(outcome
            .events
            .iter()
            .any(|event| event.to == "awarded" && event.entity_type == "rfq"));
    }

    #[test]
    fn simulator_with_negotiation_agrees_when_total_matches() {
        let mut scenario = base_scenario();
        scenario.negotiation = Some(NegotiationScript {
            session_id: "neg-1".to_string(),
            rfq_id: "rfq-1".to_string(),
            supplier_id: "sup-1".to_string(),
            rounds: vec![proposal(213_000)],
            conclude: NegotiationConclusion::Agreed,
        });
        let outcome = run_scenario(&scenario);
        assert_eq!(
            outcome.status,
            SimulationStatus::Awarded,
            "summary={} error={:?}",
            outcome.summary,
            outcome.error
        );
        assert!(outcome
            .events
            .iter()
            .any(|event| event.event_type == "negotiation.round_agreed"));
        assert!(outcome
            .events
            .iter()
            .any(|event| event.event_type == "negotiation.concluded_agreed"));
    }

    #[test]
    fn simulator_rejects_when_approval_is_missing() {
        let mut scenario = base_scenario();
        scenario.decision = AwardSimulation::Award {
            supplier_id: "sup-1".to_string(),
            approval: ApprovalMode::RequireExternal,
        };
        let outcome = run_scenario(&scenario);
        assert_eq!(outcome.status, SimulationStatus::Rejected);
        assert!(matches!(
            outcome.error,
            Some(CommercialError::ApprovalRequired(_))
        ));
        assert_eq!(outcome.award_id.as_deref(), Some("award-rfq-1"));
        assert_eq!(outcome.amount_minor, Some(213_000));
        assert!(!outcome.events.is_empty());
        assert!(!outcome.ledger.is_empty());
    }

    #[test]
    fn simulator_rejects_when_approval_is_denied() {
        let mut scenario = base_scenario();
        scenario.decision = AwardSimulation::Award {
            supplier_id: "sup-1".to_string(),
            approval: ApprovalMode::Deny,
        };
        let outcome = run_scenario(&scenario);
        assert_eq!(outcome.status, SimulationStatus::Rejected);
        assert!(matches!(
            outcome.error,
            Some(CommercialError::ApprovalDenied(_))
        ));
        assert_eq!(outcome.award_id.as_deref(), Some("award-rfq-1"));
    }

    #[test]
    fn simulator_rejects_when_approval_is_expired() {
        let mut scenario = base_scenario();
        scenario.decision = AwardSimulation::Award {
            supplier_id: "sup-1".to_string(),
            approval: ApprovalMode::Expire,
        };
        let outcome = run_scenario(&scenario);
        assert_eq!(outcome.status, SimulationStatus::Rejected);
        assert!(matches!(
            outcome.error,
            Some(CommercialError::ApprovalExpired(_))
        ));
        assert_eq!(outcome.award_id.as_deref(), Some("award-rfq-1"));
    }

    #[test]
    fn simulator_rejects_invalid_quote_without_awarding() {
        let mut scenario = base_scenario();
        scenario.quotes[0].lines[0].quantity = 99;
        let outcome = run_scenario(&scenario);
        assert_eq!(outcome.status, SimulationStatus::Failed);
        assert!(matches!(
            outcome.error,
            Some(CommercialError::QuantityMismatch { .. })
        ));
        assert_eq!(outcome.award_id, None);
    }

    #[test]
    fn simulator_rejects_when_negotiation_fails() {
        let mut scenario = base_scenario();
        scenario.negotiation = Some(NegotiationScript {
            session_id: "neg-1".to_string(),
            rfq_id: "rfq-1".to_string(),
            supplier_id: "sup-1".to_string(),
            rounds: vec![proposal(213_000)],
            conclude: NegotiationConclusion::Failed,
        });
        let outcome = run_scenario(&scenario);
        assert_eq!(
            outcome.status,
            SimulationStatus::Rejected,
            "summary={} error={:?}",
            outcome.summary,
            outcome.error
        );
        assert!(outcome.summary.contains("negotiation concluded failed"));
        assert_eq!(outcome.award_id, None);
    }

    #[test]
    fn simulator_reject_decision_is_recorded() {
        let mut scenario = base_scenario();
        scenario.decision = AwardSimulation::Reject {
            supplier_id: "sup-1".to_string(),
            reason: "supplier no longer qualified".to_string(),
        };
        let outcome = run_scenario(&scenario);
        assert_eq!(outcome.status, SimulationStatus::Rejected);
        assert!(outcome.summary.contains("supplier no longer qualified"));
        assert_eq!(outcome.award_id.as_deref(), Some("award-rfq-1"));
        assert_eq!(outcome.amount_minor, Some(213_000));
        assert!(outcome
            .events
            .iter()
            .any(|event| event.entity_type == "award" && event.to == "rejected"));
    }

    #[test]
    fn simulator_is_deterministic() {
        let scenario = base_scenario();
        let first = run_scenario(&scenario);
        let second = run_scenario(&scenario);
        assert_eq!(first.status, second.status);
        assert_eq!(first.summary, second.summary);
        assert_eq!(
            format!("{:?}", first.events),
            format!("{:?}", second.events)
        );
        assert_eq!(first.ledger, second.ledger);
    }
}
