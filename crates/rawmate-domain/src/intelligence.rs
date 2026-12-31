//! Phase 10 — shared intelligence: deterministic aggregation, suppression,
//! epsilon budget accounting, idempotency, and privacy rules.
//!
//! This module is pure domain logic: no database, CLI, network, timers, or
//! runtime mutation. It implements the aggregation-level contract in
//! `docs/PHASE10_INTELLIGENCE.md`.
//!
//! Scope and honest limits:
//! - Privacy unit is the tenant organization. Contacts and inferred data are
//!   never public; network aggregation requires an active tenant opt-in plus a
//!   matching consent reference. `Public` observations are review-gated and
//!   are not eligible for network aggregation in this module.
//! - Suppression is a disclosure control, not a differential-privacy proof.
//!   `Epsilon` is an accounting unit (thousandths: 250 = 0.250), not a
//!   calibrated noise mechanism and not a guarantee. No noise is added.
//! - The illustrative thresholds (10 tenants / 25 observations / 3 sources)
//!   come from the design doc's discussion and are not universal policy.
//! - Missing data is unknown, never zero. A release that is not `confirmed`
//!   carries no value and states its reasons and completeness.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::common::{normalize_currency, resolve_visibility, DomainError, Money, Visibility};

pub const INTELLIGENCE_METHODOLOGY: &str = "rawmate-intelligence-0.1.0";

// ---------------------------------------------------------------- epsilon

/// Epsilon in thousandths: 250 means 0.250. Integer units keep budget
/// accounting exact and deterministic; there is no floating-point epsilon.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Epsilon(u64);

impl Epsilon {
    pub fn from_thousandths(value: u64) -> Self {
        Self(value)
    }

    pub fn thousandths(self) -> u64 {
        self.0
    }

    pub const ZERO: Self = Self(0);

    pub fn saturating_add(self, other: Self) -> Self {
        Self(self.0.saturating_add(other.0))
    }

    pub fn saturating_sub(self, other: Self) -> Self {
        Self(self.0.saturating_sub(other.0))
    }
}

impl std::fmt::Display for Epsilon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{:03}", self.0 / 1000, self.0 % 1000)
    }
}

// ---------------------------------------------------------------- taxonomy

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DataFamily {
    Demand,
    Response,
    PriceBand,
}

impl DataFamily {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Demand => "demand",
            Self::Response => "response",
            Self::PriceBand => "price_band",
        }
    }
}

impl std::fmt::Display for DataFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Metric {
    Quantity,
    Price,
    ResponseMinutes,
    LeadTimeMinutes,
}

impl Metric {
    pub fn family(self) -> DataFamily {
        match self {
            Self::Quantity => DataFamily::Demand,
            Self::Price => DataFamily::PriceBand,
            Self::ResponseMinutes | Self::LeadTimeMinutes => DataFamily::Response,
        }
    }

    pub fn is_money(self) -> bool {
        matches!(self, Self::Price)
    }

    pub fn is_minutes(self) -> bool {
        matches!(self, Self::ResponseMinutes | Self::LeadTimeMinutes)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quantity => "quantity",
            Self::Price => "price_minor_units",
            Self::ResponseMinutes => "response_minutes",
            Self::LeadTimeMinutes => "lead_time_minutes",
        }
    }
}

impl std::fmt::Display for Metric {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------- sharing and consent

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SharingScope {
    Private,
    Partner {
        partner_id: String,
        consent_ref: String,
        expires_at: DateTime<Utc>,
    },
    Network {
        consent_ref: String,
        scope_id: String,
    },
}

impl SharingScope {
    pub fn is_private(&self) -> bool {
        matches!(self, Self::Private)
    }

    pub fn is_network(&self) -> bool {
        matches!(self, Self::Network { .. })
    }

    pub fn partner_id(&self) -> Option<&str> {
        match self {
            Self::Partner { partner_id, .. } => Some(partner_id),
            _ => None,
        }
    }
}

/// A tenant's scoped, revocable opt-in to contribute one data family to one
/// network scope. A boolean opt-in is intentionally not enough: family and
/// scope must match the observation, and revocation is timestamped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptIn {
    pub tenant_id: String,
    pub family: DataFamily,
    pub scope_id: String,
    pub consent_ref: String,
    pub granted_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

impl OptIn {
    pub fn new(
        tenant_id: impl Into<String>,
        family: DataFamily,
        scope_id: impl Into<String>,
        consent_ref: impl Into<String>,
        granted_at: DateTime<Utc>,
        revoked_at: Option<DateTime<Utc>>,
    ) -> Result<Self, DomainError> {
        let tenant_id = tenant_id.into();
        let scope_id = scope_id.into();
        let consent_ref = consent_ref.into();
        if tenant_id.trim().is_empty()
            || scope_id.trim().is_empty()
            || consent_ref.trim().is_empty()
        {
            return Err(DomainError::Validation(
                "tenant, scope, and consent ref must not be empty".to_string(),
            ));
        }
        if let Some(revoked_at) = revoked_at {
            if revoked_at <= granted_at {
                return Err(DomainError::Validation(
                    "opt-in revocation must be after grant".to_string(),
                ));
            }
        }
        Ok(Self {
            tenant_id,
            family,
            scope_id,
            consent_ref,
            granted_at,
            revoked_at,
        })
    }

    pub fn is_active_at(&self, at: DateTime<Utc>) -> bool {
        self.granted_at <= at && self.revoked_at.map_or(true, |revoked| at < revoked)
    }
}

// ---------------------------------------------------------------- observations

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObservationValue {
    Count(i64),
    Money(Money),
    Minutes(u64),
}

/// One append-only, tenant-scoped observation. Construct with
/// [`ObservationDraft`] so invariants (metric/value compatibility, visibility
/// caps, sharing/visibility consistency) are enforced at the boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observation {
    observation_id: String,
    tenant_id: String,
    source_id: String,
    family: DataFamily,
    entity_type: String,
    entity_key: String,
    metric: Metric,
    value: ObservationValue,
    period_start: NaiveDate,
    period_end: NaiveDate,
    observed_at: DateTime<Utc>,
    idempotency_key: String,
    sharing: SharingScope,
    visibility: Visibility,
    inferred: bool,
    is_contact: bool,
    region: Option<String>,
    basis: Option<String>,
    supersedes: Option<String>,
    retracted: bool,
    reviewed_public: bool,
}

impl Observation {
    pub fn validate(&self) -> Result<(), DomainError> {
        validate_observation(
            &self.tenant_id,
            &self.source_id,
            self.family,
            &self.entity_type,
            &self.entity_key,
            self.metric,
            &self.value,
            self.period_start,
            self.period_end,
            self.observed_at,
            &self.idempotency_key,
            &self.sharing,
            self.visibility,
            self.inferred,
            self.is_contact,
            self.supersedes.as_deref(),
            self.reviewed_public,
        )
    }

    pub fn observation_id(&self) -> &str {
        &self.observation_id
    }

    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    pub fn source_id(&self) -> &str {
        &self.source_id
    }

    pub fn family(&self) -> DataFamily {
        self.family
    }

    pub fn metric(&self) -> Metric {
        self.metric
    }

    pub fn entity_key(&self) -> &str {
        &self.entity_key
    }

    pub fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }

    pub fn sharing(&self) -> &SharingScope {
        &self.sharing
    }

    pub fn visibility(&self) -> Visibility {
        self.visibility
    }

    pub fn is_inferred(&self) -> bool {
        self.inferred
    }

    pub fn is_contact(&self) -> bool {
        self.is_contact
    }

    pub fn is_retracted(&self) -> bool {
        self.retracted
    }
}

/// Validation helper: checks every semantic constraint on a draft observation.
/// The 17 inputs mirror the full draft shape by design.
#[allow(clippy::too_many_arguments)]
fn validate_observation(
    tenant_id: &str,
    source_id: &str,
    family: DataFamily,
    entity_type: &str,
    entity_key: &str,
    metric: Metric,
    value: &ObservationValue,
    period_start: NaiveDate,
    period_end: NaiveDate,
    observed_at: DateTime<Utc>,
    idempotency_key: &str,
    sharing: &SharingScope,
    visibility: Visibility,
    inferred: bool,
    is_contact: bool,
    supersedes: Option<&str>,
    reviewed_public: bool,
) -> Result<(), DomainError> {
    let _ = observed_at;
    for (value, field) in [
        (tenant_id, "tenant_id"),
        (source_id, "source_id"),
        (entity_type, "entity_type"),
        (entity_key, "entity_key"),
        (idempotency_key, "idempotency_key"),
    ] {
        if value.trim().is_empty() {
            return Err(DomainError::Validation(format!(
                "{field} must not be empty"
            )));
        }
    }
    if period_end < period_start {
        return Err(DomainError::Validation(
            "observation period end precedes period start".to_string(),
        ));
    }
    if let Some(supersedes) = supersedes {
        if supersedes.trim().is_empty() {
            return Err(DomainError::Validation(
                "supersedes must not be empty".to_string(),
            ));
        }
    }

    match (metric, value) {
        (Metric::Quantity, ObservationValue::Count(count)) => {
            if *count < 0 {
                return Err(DomainError::Validation(
                    "quantity must be non-negative".to_string(),
                ));
            }
        }
        (Metric::Price, ObservationValue::Money(money)) => {
            if money.minor_units < 0 {
                return Err(DomainError::Validation(
                    "price must be non-negative".to_string(),
                ));
            }
            normalize_currency(&money.currency)?;
        }
        (Metric::ResponseMinutes | Metric::LeadTimeMinutes, ObservationValue::Minutes(_)) => {}
        _ => {
            return Err(DomainError::Validation(format!(
                "metric {metric} requires a matching value (quantity, money, or minutes)"
            )));
        }
    }
    if metric.family() != family {
        return Err(DomainError::Validation(format!(
            "metric {metric} belongs to family {} but observation declares {}",
            metric.family().as_str(),
            family.as_str()
        )));
    }

    // Visibility caps come from the shared primitive: inferred data is never
    // public, and contacts are capped at shared.
    resolve_visibility(visibility, inferred, is_contact)?;

    match sharing {
        SharingScope::Private => {
            if visibility == Visibility::Public {
                return Err(DomainError::Validation(
                    "private observations cannot have public visibility".to_string(),
                ));
            }
        }
        SharingScope::Partner {
            partner_id,
            consent_ref,
            ..
        } => {
            if partner_id.trim().is_empty() || consent_ref.trim().is_empty() {
                return Err(DomainError::Validation(
                    "partner sharing requires partner_id and consent_ref".to_string(),
                ));
            }
            if visibility == Visibility::Public {
                return Err(DomainError::Validation(
                    "partner sharing cannot have public visibility".to_string(),
                ));
            }
        }
        SharingScope::Network {
            consent_ref,
            scope_id,
        } => {
            if consent_ref.trim().is_empty() || scope_id.trim().is_empty() {
                return Err(DomainError::Validation(
                    "network sharing requires consent_ref and scope_id".to_string(),
                ));
            }
            if visibility != Visibility::Shared
                && !(visibility == Visibility::Public && reviewed_public)
            {
                return Err(DomainError::Validation(
                    "network contributions must be shared, or public only with review".to_string(),
                ));
            }
        }
    }
    let _ = family;
    Ok(())
}

/// Builder for [`Observation`]. All setters are consumed-and-returned so a
/// fixture reads as one expression; `build` enforces every invariant.
#[derive(Clone, Debug, Default)]
pub struct ObservationDraft {
    tenant_id: String,
    source_id: String,
    family: Option<DataFamily>,
    entity_type: String,
    entity_key: String,
    metric: Option<Metric>,
    value: Option<ObservationValue>,
    period_start: Option<NaiveDate>,
    period_end: Option<NaiveDate>,
    observed_at: Option<DateTime<Utc>>,
    idempotency_key: String,
    sharing: Option<SharingScope>,
    visibility: Option<Visibility>,
    inferred: bool,
    is_contact: bool,
    region: Option<String>,
    basis: Option<String>,
    supersedes: Option<String>,
    retracted: bool,
    reviewed_public: bool,
}

impl ObservationDraft {
    pub fn new(
        tenant_id: impl Into<String>,
        source_id: impl Into<String>,
        key: impl Into<String>,
    ) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            source_id: source_id.into(),
            idempotency_key: key.into(),
            ..Self::default()
        }
    }

    pub fn tenant(mut self, tenant_id: impl Into<String>) -> Self {
        self.tenant_id = tenant_id.into();
        self
    }

    pub fn source(mut self, source_id: impl Into<String>) -> Self {
        self.source_id = source_id.into();
        self
    }

    pub fn family(mut self, family: DataFamily) -> Self {
        self.family = Some(family);
        self
    }

    pub fn entity_type(mut self, entity_type: impl Into<String>) -> Self {
        self.entity_type = entity_type.into();
        self
    }

    pub fn entity_key(mut self, entity_key: impl Into<String>) -> Self {
        self.entity_key = entity_key.into();
        self
    }

    pub fn metric(mut self, metric: Metric) -> Self {
        self.metric = Some(metric);
        if self.family.is_none() {
            self.family = Some(metric.family());
        }
        self
    }

    pub fn quantity(mut self, value: i64) -> Self {
        self.metric = Some(Metric::Quantity);
        self.value = Some(ObservationValue::Count(value));
        if self.family.is_none() {
            self.family = Some(DataFamily::Demand);
        }
        self
    }

    pub fn price(mut self, minor_units: i64, currency: &str) -> Result<Self, DomainError> {
        let money = Money::new(minor_units, currency)?;
        self.metric = Some(Metric::Price);
        self.value = Some(ObservationValue::Money(money));
        if self.family.is_none() {
            self.family = Some(DataFamily::PriceBand);
        }
        Ok(self)
    }

    pub fn minutes(mut self, value: u64, lead_time: bool) -> Self {
        self.metric = Some(if lead_time {
            Metric::LeadTimeMinutes
        } else {
            Metric::ResponseMinutes
        });
        self.value = Some(ObservationValue::Minutes(value));
        if self.family.is_none() {
            self.family = Some(DataFamily::Response);
        }
        self
    }

    pub fn period(mut self, start: NaiveDate, end: NaiveDate) -> Self {
        self.period_start = Some(start);
        self.period_end = Some(end);
        self
    }

    pub fn observed_at(mut self, at: DateTime<Utc>) -> Self {
        self.observed_at = Some(at);
        self
    }

    pub fn observed_at_rfc3339(mut self, at: &str) -> Result<Self, DomainError> {
        self.observed_at = Some(
            DateTime::parse_from_rfc3339(at)
                .map_err(|_| DomainError::Validation(format!("invalid RFC3339 timestamp: {at}")))?
                .with_timezone(&Utc),
        );
        Ok(self)
    }

    pub fn idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = key.into();
        self
    }

    pub fn private(mut self) -> Self {
        self.sharing = Some(SharingScope::Private);
        self
    }

    pub fn sharing_scope(mut self, sharing: SharingScope) -> Self {
        self.sharing = Some(sharing);
        self
    }

    pub fn partner(
        mut self,
        partner_id: impl Into<String>,
        consent_ref: impl Into<String>,
        expires_at: DateTime<Utc>,
    ) -> Self {
        self.sharing = Some(SharingScope::Partner {
            partner_id: partner_id.into(),
            consent_ref: consent_ref.into(),
            expires_at,
        });
        self
    }

    pub fn network(mut self, consent_ref: impl Into<String>, scope_id: impl Into<String>) -> Self {
        self.sharing = Some(SharingScope::Network {
            consent_ref: consent_ref.into(),
            scope_id: scope_id.into(),
        });
        self
    }

    pub fn visibility(mut self, visibility: Visibility) -> Self {
        self.visibility = Some(visibility);
        self
    }

    pub fn inferred(mut self, inferred: bool) -> Self {
        self.inferred = inferred;
        self
    }

    pub fn contact(mut self, is_contact: bool) -> Self {
        self.is_contact = is_contact;
        self
    }

    pub fn region(mut self, region: impl Into<String>) -> Self {
        self.region = Some(region.into());
        self
    }

    pub fn basis(mut self, basis: impl Into<String>) -> Self {
        self.basis = Some(basis.into());
        self
    }

    pub fn supersedes(mut self, observation_id: impl Into<String>) -> Self {
        self.supersedes = Some(observation_id.into());
        self
    }

    pub fn retracted(mut self, retracted: bool) -> Self {
        self.retracted = retracted;
        self
    }

    pub fn reviewed_public(mut self, reviewed: bool) -> Self {
        self.reviewed_public = reviewed;
        self
    }

    pub fn build(self) -> Result<Observation, DomainError> {
        let family = self
            .family
            .ok_or_else(|| DomainError::Validation("family is required".to_string()))?;
        let metric = self
            .metric
            .ok_or_else(|| DomainError::Validation("metric is required".to_string()))?;
        let value = self
            .value
            .ok_or_else(|| DomainError::Validation("value is required".to_string()))?;
        let period_start = self
            .period_start
            .ok_or_else(|| DomainError::Validation("period_start is required".to_string()))?;
        let period_end = self
            .period_end
            .ok_or_else(|| DomainError::Validation("period_end is required".to_string()))?;
        let observed_at = self
            .observed_at
            .ok_or_else(|| DomainError::Validation("observed_at is required".to_string()))?;
        let visibility = self.visibility.unwrap_or(Visibility::Private);
        let sharing = self.sharing.unwrap_or(SharingScope::Private);

        validate_observation(
            &self.tenant_id,
            &self.source_id,
            family,
            &self.entity_type,
            &self.entity_key,
            metric,
            &value,
            period_start,
            period_end,
            observed_at,
            &self.idempotency_key,
            &sharing,
            visibility,
            self.inferred,
            self.is_contact,
            self.supersedes.as_deref(),
            self.reviewed_public,
        )?;

        let observation_id =
            derive_observation_id(&self.tenant_id, &self.idempotency_key, observed_at, &value);

        Ok(Observation {
            observation_id,
            tenant_id: self.tenant_id,
            source_id: self.source_id,
            family,
            entity_type: self.entity_type,
            entity_key: self.entity_key,
            metric,
            value,
            period_start,
            period_end,
            observed_at,
            idempotency_key: self.idempotency_key,
            sharing,
            visibility,
            inferred: self.inferred,
            is_contact: self.is_contact,
            region: self.region,
            basis: self.basis,
            supersedes: self.supersedes,
            retracted: self.retracted,
            reviewed_public: self.reviewed_public,
        })
    }
}

fn derive_observation_id(
    tenant_id: &str,
    idempotency_key: &str,
    observed_at: DateTime<Utc>,
    value: &ObservationValue,
) -> String {
    let raw = format!(
        "{tenant_id}\u{1f}{idempotency_key}\u{1f}{}\u{1f}{value:?}",
        observed_at.to_rfc3339()
    );
    format!("obs_{:016x}", fnv1a(&raw))
}

fn fnv1a(input: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

// ---------------------------------------------------------------- aggregate key and value

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AggregateKey {
    pub family: DataFamily,
    pub metric: Metric,
    pub entity_type: String,
    pub entity_key: String,
    pub region: Option<String>,
    pub period_bucket: String,
    pub currency: Option<String>,
    pub basis: Option<String>,
}

impl AggregateKey {
    /// Plain constructor with the full key shape; 8 inputs are inherent to the
    /// bucket definition (family, metric, entity, region, period, currency, basis).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        family: DataFamily,
        metric: Metric,
        entity_type: impl Into<String>,
        entity_key: impl Into<String>,
        region: Option<String>,
        period_start: NaiveDate,
        currency: Option<String>,
        basis: Option<String>,
    ) -> Self {
        let period_bucket = month_bucket(period_start);
        let currency = currency
            .map(|currency| normalize_currency(&currency).unwrap_or_else(|_| currency.clone()));
        Self {
            family,
            metric,
            entity_type: entity_type.into(),
            entity_key: entity_key.into(),
            region,
            period_bucket,
            currency,
            basis,
        }
    }

    /// Start-month bucketing: the bucket is the calendar month of the
    /// observation's period start. A period spanning months is assigned to its
    /// start month rather than silently split or pooled.
    pub fn period_bucket(&self) -> &str {
        &self.period_bucket
    }
}

impl std::fmt::Display for AggregateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}/{}/{}/{}/{}/{}/{}",
            self.family,
            self.metric,
            self.entity_type,
            self.entity_key,
            self.region.as_deref().unwrap_or("-"),
            self.period_bucket,
            self.currency.as_deref().unwrap_or("-"),
        )?;
        write!(f, "/{}", self.basis.as_deref().unwrap_or("-"))
    }
}

fn month_bucket(date: NaiveDate) -> String {
    format!("{}-{:02}", date.year(), date.month0() + 1)
}

fn aggregate_key(observation: &Observation) -> AggregateKey {
    let currency = match observation.value {
        ObservationValue::Money(ref money) => Some(money.currency.clone()),
        _ => None,
    };
    AggregateKey {
        family: observation.family,
        metric: observation.metric,
        entity_type: observation.entity_type.clone(),
        entity_key: observation.entity_key.clone(),
        region: observation.region.clone(),
        period_bucket: month_bucket(observation.period_start),
        currency,
        basis: observation.basis.clone(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AggregateValue {
    Count {
        sum: i64,
        median: i64,
        low: i64,
        high: i64,
    },
    Money {
        sum: Money,
        median: i64,
        low: i64,
        high: i64,
    },
    Minutes {
        sum: u64,
        median: u64,
        low: u64,
        high: u64,
    },
}

impl AggregateValue {
    pub fn currency(&self) -> Option<&str> {
        match self {
            Self::Money { sum, .. } => Some(&sum.currency),
            _ => None,
        }
    }

    /// The reported band is an interquartile band plus a median, never a min
    /// or max: extremes can identify a record in a small cell.
    pub fn summary(&self) -> String {
        match self {
            Self::Count {
                sum,
                median,
                low,
                high,
            } => format!("count sum {sum}, median {median}, IQR {low}-{high}"),
            Self::Money {
                sum,
                median,
                low,
                high,
            } => format!(
                "money sum {} ({}), median {}, IQR {}-{} {}",
                sum.minor_units, sum.currency, median, low, high, sum.currency
            ),
            Self::Minutes {
                sum,
                median,
                low,
                high,
            } => format!("minutes sum {sum}, median {median}, IQR {low}-{high}"),
        }
    }
}

impl std::fmt::Display for AggregateValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.summary())
    }
}

// ---------------------------------------------------------------- counts and aggregates

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellCounts {
    pub observations: u32,
    pub tenants: u32,
    pub sources: u32,
}

impl CellCounts {
    fn zero() -> Self {
        Self {
            observations: 0,
            tenants: 0,
            sources: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExclusionCounts {
    pub private: u32,
    pub partner: u32,
    pub no_consent: u32,
    pub contacts: u32,
    pub retracted: u32,
    pub superseded: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Aggregate {
    pub key: AggregateKey,
    /// Every row received for the bucket, including private, retracted, and
    /// superseded rows. Used to distinguish "no data" from "data exists but
    /// nothing eligible".
    pub received_observations: u32,
    pub counts: CellCounts,
    pub excluded: ExclusionCounts,
    pub capped_observations: u32,
    pub value: Option<AggregateValue>,
    /// Window coverage in basis points (10000 = fully closed/covered).
    pub completeness_bp: u64,
    pub data_complete: bool,
    /// Largest single-tenant share of the summed value, in basis points.
    pub max_tenant_share_bp: u64,
    pub overflow: bool,
}

fn empty_aggregate(key: &AggregateKey) -> Aggregate {
    Aggregate {
        key: key.clone(),
        received_observations: 0,
        counts: CellCounts::zero(),
        excluded: ExclusionCounts::default(),
        capped_observations: 0,
        value: None,
        completeness_bp: 0,
        data_complete: false,
        max_tenant_share_bp: 0,
        overflow: false,
    }
}

pub fn aggregate_network(
    observations: &[Observation],
    context: &NetworkContext<'_>,
) -> Vec<Aggregate> {
    let superseded_ids: HashSet<&str> = observations
        .iter()
        .filter_map(|observation| observation.supersedes.as_deref())
        .collect();

    let mut buckets: BTreeMap<AggregateKey, BucketAccum<'_>> = BTreeMap::new();
    for observation in observations {
        let key = aggregate_key(observation);
        let bucket = buckets.entry(key).or_default();
        bucket.received += 1;

        if observation.retracted {
            bucket.excluded.retracted += 1;
            continue;
        }
        if superseded_ids.contains(observation.observation_id.as_str()) {
            bucket.excluded.superseded += 1;
            continue;
        }
        if !context.is_eligible(observation) {
            match &observation.sharing {
                SharingScope::Private => bucket.excluded.private += 1,
                SharingScope::Partner { .. } => bucket.excluded.partner += 1,
                SharingScope::Network { .. } => {
                    if observation.is_contact {
                        bucket.excluded.contacts += 1;
                    } else {
                        bucket.excluded.no_consent += 1;
                    }
                }
            }
            continue;
        }
        bucket.eligible.push(observation);
    }

    let mut aggregates = Vec::with_capacity(buckets.len());
    for (key, mut bucket) in buckets {
        bucket.eligible.sort_by(|left, right| {
            left.observed_at
                .cmp(&right.observed_at)
                .then_with(|| left.observation_id.cmp(&right.observation_id))
        });

        let cap = context.policy.max_contributions_per_tenant;
        let mut kept: Vec<&Observation> = Vec::new();
        let mut per_tenant: BTreeMap<&str, u32> = BTreeMap::new();
        let mut capped = 0u32;
        for observation in &bucket.eligible {
            let count = per_tenant
                .entry(observation.tenant_id.as_str())
                .or_insert(0);
            if *count >= cap {
                capped += 1;
                continue;
            }
            *count += 1;
            kept.push(observation);
        }

        let counts = CellCounts {
            observations: kept.len() as u32,
            tenants: kept
                .iter()
                .map(|observation| observation.tenant_id.as_str())
                .collect::<BTreeSet<&str>>()
                .len() as u32,
            sources: kept
                .iter()
                .map(|observation| observation.source_id.as_str())
                .collect::<BTreeSet<&str>>()
                .len() as u32,
        };

        let value = compute_value(key.metric, &kept);
        let overflow = value.is_none() && !kept.is_empty();
        let max_share = max_tenant_share_bp(key.metric, &kept);
        let completeness_bp = if bucket.eligible.is_empty() {
            0
        } else {
            let (period_start, period_end) = eligible_window(&bucket.eligible);
            completeness_bp(period_start, period_end, context.as_of)
        };

        aggregates.push(Aggregate {
            key,
            received_observations: bucket.received,
            counts,
            excluded: bucket.excluded,
            capped_observations: capped,
            value: if overflow { None } else { value },
            completeness_bp,
            data_complete: completeness_bp == 10_000,
            max_tenant_share_bp: max_share,
            overflow,
        });
    }
    aggregates.sort_by(|left, right| left.key.cmp(&right.key));
    aggregates
}

#[derive(Default)]
struct BucketAccum<'a> {
    eligible: Vec<&'a Observation>,
    excluded: ExclusionCounts,
    received: u32,
}

fn eligible_window(eligible: &[&Observation]) -> (NaiveDate, NaiveDate) {
    let mut start = eligible[0].period_start;
    let mut end = eligible[0].period_end;
    for observation in &eligible[1..] {
        start = start.min(observation.period_start);
        end = end.max(observation.period_end);
    }
    (start, end)
}

fn completeness_bp(start: NaiveDate, end: NaiveDate, as_of: DateTime<Utc>) -> u64 {
    let as_of_date = as_of.date_naive();
    if as_of_date < start {
        return 0;
    }
    if as_of_date >= end {
        return 10_000;
    }
    let total_days = (end - start).num_days() + 1;
    let elapsed_days = (as_of_date - start).num_days() + 1;
    if total_days <= 0 {
        return 10_000;
    }
    ((elapsed_days as u64 * 10_000) / total_days as u64).min(10_000)
}

fn compute_value(metric: Metric, kept: &[&Observation]) -> Option<AggregateValue> {
    match metric {
        Metric::Quantity => {
            let mut values: Vec<i64> = kept
                .iter()
                .map(|observation| match observation.value {
                    ObservationValue::Count(value) => Some(value),
                    _ => None,
                })
                .collect::<Option<Vec<i64>>>()?;
            values.sort_unstable();
            let mut sum = 0_i64;
            for value in &values {
                sum = sum.checked_add(*value)?;
            }
            Some(AggregateValue::Count {
                sum,
                median: nearest_rank(&values, 1, 2),
                low: nearest_rank(&values, 1, 4),
                high: nearest_rank(&values, 3, 4),
            })
        }
        Metric::Price => {
            let mut values: Vec<i64> = kept
                .iter()
                .map(|observation| match &observation.value {
                    ObservationValue::Money(money) => Some(money.minor_units),
                    _ => None,
                })
                .collect::<Option<Vec<i64>>>()?;
            values.sort_unstable();
            let first = kept.first()?;
            let ObservationValue::Money(first_money) = &first.value else {
                return None;
            };
            let mut sum = first_money.clone();
            for observation in &kept[1..] {
                let ObservationValue::Money(money) = &observation.value else {
                    return None;
                };
                sum = sum.checked_add(money.clone()).ok()?;
            }
            Some(AggregateValue::Money {
                sum,
                median: nearest_rank(&values, 1, 2),
                low: nearest_rank(&values, 1, 4),
                high: nearest_rank(&values, 3, 4),
            })
        }
        Metric::ResponseMinutes | Metric::LeadTimeMinutes => {
            let mut values: Vec<u64> = kept
                .iter()
                .map(|observation| match &observation.value {
                    ObservationValue::Minutes(value) => Some(*value),
                    _ => None,
                })
                .collect::<Option<Vec<u64>>>()?;
            values.sort_unstable();
            let mut sum = 0_u64;
            for value in &values {
                sum = sum.checked_add(*value)?;
            }
            Some(AggregateValue::Minutes {
                sum,
                median: nearest_rank(&values, 1, 2),
                low: nearest_rank(&values, 1, 4),
                high: nearest_rank(&values, 3, 4),
            })
        }
    }
}

fn nearest_rank<T: Copy + Ord>(sorted: &[T], q_num: u64, q_den: u64) -> T {
    debug_assert!(!sorted.is_empty());
    let index = (q_num * sorted.len() as u64)
        .div_ceil(q_den)
        .saturating_sub(1) as usize;
    sorted[index.min(sorted.len() - 1)]
}

fn max_tenant_share_bp(metric: Metric, kept: &[&Observation]) -> u64 {
    if kept.is_empty() {
        return 0;
    }
    let mut totals: BTreeMap<&str, i128> = BTreeMap::new();
    let mut grand_total: i128 = 0;
    for observation in kept {
        let amount: i128 = match (metric, &observation.value) {
            (Metric::Quantity, ObservationValue::Count(value)) => i128::from(*value),
            (Metric::Price, ObservationValue::Money(money)) => i128::from(money.minor_units),
            (
                Metric::ResponseMinutes | Metric::LeadTimeMinutes,
                ObservationValue::Minutes(value),
            ) => i128::from(*value),
            _ => return 0,
        };
        *totals.entry(observation.tenant_id.as_str()).or_insert(0) += amount;
        grand_total += amount;
    }
    if grand_total <= 0 {
        return 0;
    }
    let max = totals.values().copied().max().unwrap_or(0);
    ((max * 10_000) / grand_total).min(10_000) as u64
}

// ---------------------------------------------------------------- policy and context

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AggregationPolicy {
    pub min_tenants: u32,
    pub min_observations: u32,
    pub min_sources: u32,
    pub max_contributions_per_tenant: u32,
    pub max_tenant_value_share_bp: u64,
    pub min_hypothesis_completeness_bp: u64,
    pub epsilon_per_cell: Epsilon,
    pub budget_limit: Epsilon,
}

impl Default for AggregationPolicy {
    fn default() -> Self {
        Self {
            // Illustrative defaults from the design discussion, not universal
            // policy: 10 distinct tenants AND 25 observations AND 3 sources.
            min_tenants: 10,
            min_observations: 25,
            min_sources: 3,
            max_contributions_per_tenant: 5,
            max_tenant_value_share_bp: 5_000,
            min_hypothesis_completeness_bp: 5_000,
            epsilon_per_cell: Epsilon::from_thousandths(250),
            budget_limit: Epsilon::from_thousandths(1_000),
        }
    }
}

impl AggregationPolicy {
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.min_tenants == 0 || self.min_observations == 0 || self.min_sources == 0 {
            return Err(DomainError::Validation(
                "minimum tenant/observation/source thresholds must be positive".to_string(),
            ));
        }
        if self.max_contributions_per_tenant == 0 {
            return Err(DomainError::Validation(
                "max_contributions_per_tenant must be positive".to_string(),
            ));
        }
        if self.max_tenant_value_share_bp > 10_000 {
            return Err(DomainError::Validation(
                "max_tenant_value_share_bp must be <= 10000".to_string(),
            ));
        }
        if self.min_hypothesis_completeness_bp > 10_000 {
            return Err(DomainError::Validation(
                "min_hypothesis_completeness_bp must be <= 10000".to_string(),
            ));
        }
        if self.epsilon_per_cell == Epsilon::ZERO {
            return Err(DomainError::Validation(
                "epsilon_per_cell must be positive".to_string(),
            ));
        }
        Ok(())
    }

    pub fn policy_fingerprint(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}|{}|{}",
            INTELLIGENCE_METHODOLOGY,
            self.min_tenants,
            self.min_observations,
            self.min_sources,
            self.max_contributions_per_tenant,
            self.max_tenant_value_share_bp,
            self.min_hypothesis_completeness_bp,
            self.epsilon_per_cell.thousandths(),
            self.budget_limit.thousandths(),
        )
    }
}

pub struct NetworkContext<'a> {
    pub policy: &'a AggregationPolicy,
    pub opt_ins: &'a [OptIn],
    pub as_of: DateTime<Utc>,
}

impl<'a> NetworkContext<'a> {
    pub fn new(policy: &'a AggregationPolicy, opt_ins: &'a [OptIn], as_of: DateTime<Utc>) -> Self {
        Self {
            policy,
            opt_ins,
            as_of,
        }
    }

    pub fn is_opt_in(&self, observation: &Observation) -> bool {
        match &observation.sharing {
            SharingScope::Network {
                consent_ref,
                scope_id,
            } => self.opt_ins.iter().any(|opt_in| {
                opt_in.tenant_id == observation.tenant_id
                    && opt_in.family == observation.family
                    && opt_in.scope_id == *scope_id
                    && opt_in.consent_ref == *consent_ref
                    && opt_in.is_active_at(self.as_of)
            }),
            _ => false,
        }
    }

    /// Network eligibility: network scope, active matching opt-in, shared
    /// visibility (public is review-gated), not a contact, not retracted.
    /// Supersession is handled by the aggregator so it can count it.
    pub fn is_eligible(&self, observation: &Observation) -> bool {
        let network_public =
            observation.visibility == Visibility::Public && observation.reviewed_public;
        !observation.retracted
            && observation.sharing.is_network()
            && !observation.is_contact
            && (observation.visibility == Visibility::Shared || network_public)
            && self.is_opt_in(observation)
    }
}

// ---------------------------------------------------------------- release status and reasons

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ReleaseStatus {
    Confirmed,
    Hypothesis,
    InsufficientData,
    Suppressed,
}

impl ReleaseStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Hypothesis => "hypothesis",
            Self::InsufficientData => "insufficient_data",
            Self::Suppressed => "suppressed",
        }
    }

    pub fn is_published(self) -> bool {
        matches!(self, Self::Confirmed | Self::Hypothesis)
    }

    /// Ordering for a whole release: the worst cell state dominates.
    pub fn worst(self, other: Self) -> Self {
        if self >= other {
            self
        } else {
            other
        }
    }
}

impl std::fmt::Display for ReleaseStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReasonCode {
    DataComplete,
    BelowMinimumTenants {
        actual: u32,
        required: u32,
    },
    BelowMinimumObservations {
        actual: u32,
        required: u32,
    },
    BelowMinimumSources {
        actual: u32,
        required: u32,
    },
    PartialData {
        completeness_bp: u64,
    },
    CoverageIncomplete {
        completeness_bp: u64,
    },
    PeriodNotStarted,
    NoObservations,
    NoEligibleObservations,
    NoActiveObservations,
    DominantContributor {
        max_share_bp: u64,
        max_allowed_bp: u64,
    },
    BudgetExhausted {
        requested: Epsilon,
        remaining: Epsilon,
    },
    NumericOverflow,
}

impl ReasonCode {
    pub fn code(&self) -> &'static str {
        match self {
            Self::DataComplete => "data_complete",
            Self::BelowMinimumTenants { .. } => "below_minimum_tenants",
            Self::BelowMinimumObservations { .. } => "below_minimum_observations",
            Self::BelowMinimumSources { .. } => "below_minimum_sources",
            Self::PartialData { .. } => "partial_data",
            Self::CoverageIncomplete { .. } => "coverage_incomplete",
            Self::PeriodNotStarted => "period_not_started",
            Self::NoObservations => "no_observations",
            Self::NoEligibleObservations => "no_eligible_observations",
            Self::NoActiveObservations => "no_active_observations",
            Self::DominantContributor { .. } => "dominant_contributor",
            Self::BudgetExhausted { .. } => "budget_exhausted",
            Self::NumericOverflow => "numeric_overflow",
        }
    }
}

impl std::fmt::Display for ReasonCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DataComplete => f.write_str("data complete"),
            Self::BelowMinimumTenants { actual, required } => {
                write!(f, "tenants {actual} below minimum {required}")
            }
            Self::BelowMinimumObservations { actual, required } => {
                write!(f, "observations {actual} below minimum {required}")
            }
            Self::BelowMinimumSources { actual, required } => {
                write!(f, "sources {actual} below minimum {required}")
            }
            Self::PartialData { completeness_bp } => {
                write!(f, "partial data coverage {completeness_bp} bp")
            }
            Self::CoverageIncomplete { completeness_bp } => write!(
                f,
                "coverage {completeness_bp} bp is below the hypothesis floor"
            ),
            Self::PeriodNotStarted => f.write_str("aggregation period has not started"),
            Self::NoObservations => f.write_str("no observations in bucket"),
            Self::NoEligibleObservations => {
                f.write_str("observations exist but none are network-eligible")
            }
            Self::NoActiveObservations => {
                f.write_str("all observations are retracted or superseded")
            }
            Self::DominantContributor {
                max_share_bp,
                max_allowed_bp,
            } => write!(
                f,
                "one tenant contributes {max_share_bp} bp, above the {max_allowed_bp} bp cap"
            ),
            Self::BudgetExhausted {
                requested,
                remaining,
            } => write!(
                f,
                "epsilon budget exhausted: requested {requested}, remaining {remaining}"
            ),
            Self::NumericOverflow => f.write_str("numeric overflow while aggregating"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CoarseCount {
    Exact(u32),
    BelowMinimum { threshold: u32 },
}

impl CoarseCount {
    fn publishable(&self) -> Option<u32> {
        match self {
            Self::Exact(value) => Some(*value),
            Self::BelowMinimum { .. } => None,
        }
    }
}

impl std::fmt::Display for CoarseCount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exact(value) => write!(f, "{value}"),
            Self::BelowMinimum { threshold } => write!(f, "<{threshold}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoarseCounts {
    pub observations: CoarseCount,
    pub tenants: CoarseCount,
    pub sources: CoarseCount,
}

impl CoarseCounts {
    fn from_counts(counts: &CellCounts, policy: &AggregationPolicy) -> Self {
        Self {
            observations: coarse_count(counts.observations, policy.min_observations),
            tenants: coarse_count(counts.tenants, policy.min_tenants),
            sources: coarse_count(counts.sources, policy.min_sources),
        }
    }

    /// Exact counts only when every dimension meets its threshold; otherwise
    /// the small dimensions are reported as `<threshold`, never exact.
    pub fn all_exact(&self) -> bool {
        self.observations.publishable().is_some()
            && self.tenants.publishable().is_some()
            && self.sources.publishable().is_some()
    }
}

fn coarse_count(count: u32, minimum: u32) -> CoarseCount {
    if count >= minimum {
        CoarseCount::Exact(count)
    } else {
        CoarseCount::BelowMinimum { threshold: minimum }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellRelease {
    pub key: AggregateKey,
    pub status: ReleaseStatus,
    pub reasons: Vec<ReasonCode>,
    pub data_complete: bool,
    pub completeness_bp: u64,
    pub counts: CoarseCounts,
    pub value: Option<AggregateValue>,
    pub epsilon: Epsilon,
}

impl CellRelease {
    pub fn is_published(&self) -> bool {
        matches!(
            self.status,
            ReleaseStatus::Confirmed | ReleaseStatus::Hypothesis
        )
    }
}

/// Apply minimum aggregation, dominance, and completeness rules. Budget is
/// applied by [`IntelligenceService::release`] so a rejected query cannot
/// consume epsilon.
pub fn evaluate_aggregate(aggregate: &Aggregate, policy: &AggregationPolicy) -> CellRelease {
    let mut reasons: Vec<ReasonCode> = Vec::new();
    let counts = &aggregate.counts;
    let status = if aggregate.received_observations == 0 {
        reasons.push(ReasonCode::NoObservations);
        ReleaseStatus::InsufficientData
    } else if counts.observations == 0 {
        let has_eligible_exclusions = aggregate.excluded.private
            + aggregate.excluded.partner
            + aggregate.excluded.no_consent
            + aggregate.excluded.contacts
            > 0;
        reasons.push(if has_eligible_exclusions {
            ReasonCode::NoEligibleObservations
        } else {
            ReasonCode::NoActiveObservations
        });
        ReleaseStatus::InsufficientData
    } else if aggregate.overflow || aggregate.value.is_none() {
        reasons.push(ReasonCode::NumericOverflow);
        ReleaseStatus::InsufficientData
    } else if aggregate.completeness_bp == 0 {
        reasons.push(ReasonCode::PeriodNotStarted);
        ReleaseStatus::InsufficientData
    } else if aggregate.completeness_bp < policy.min_hypothesis_completeness_bp {
        reasons.push(ReasonCode::CoverageIncomplete {
            completeness_bp: aggregate.completeness_bp,
        });
        push_threshold_reasons(&mut reasons, counts, policy);
        ReleaseStatus::InsufficientData
    } else if counts.tenants < policy.min_tenants {
        reasons.push(ReasonCode::BelowMinimumTenants {
            actual: counts.tenants,
            required: policy.min_tenants,
        });
        if counts.observations < policy.min_observations {
            reasons.push(ReasonCode::BelowMinimumObservations {
                actual: counts.observations,
                required: policy.min_observations,
            });
        }
        if counts.sources < policy.min_sources {
            reasons.push(ReasonCode::BelowMinimumSources {
                actual: counts.sources,
                required: policy.min_sources,
            });
        }
        ReleaseStatus::Suppressed
    } else if counts.observations < policy.min_observations {
        reasons.push(ReasonCode::BelowMinimumObservations {
            actual: counts.observations,
            required: policy.min_observations,
        });
        if counts.sources < policy.min_sources {
            reasons.push(ReasonCode::BelowMinimumSources {
                actual: counts.sources,
                required: policy.min_sources,
            });
        }
        ReleaseStatus::InsufficientData
    } else if counts.sources < policy.min_sources {
        reasons.push(ReasonCode::BelowMinimumSources {
            actual: counts.sources,
            required: policy.min_sources,
        });
        ReleaseStatus::InsufficientData
    } else if aggregate.max_tenant_share_bp > policy.max_tenant_value_share_bp {
        reasons.push(ReasonCode::DominantContributor {
            max_share_bp: aggregate.max_tenant_share_bp,
            max_allowed_bp: policy.max_tenant_value_share_bp,
        });
        ReleaseStatus::Suppressed
    } else if !aggregate.data_complete {
        reasons.push(ReasonCode::PartialData {
            completeness_bp: aggregate.completeness_bp,
        });
        ReleaseStatus::Hypothesis
    } else {
        reasons.push(ReasonCode::DataComplete);
        ReleaseStatus::Confirmed
    };

    let epsilon = if status.is_published() {
        policy.epsilon_per_cell
    } else {
        Epsilon::ZERO
    };
    let value = if status.is_published() {
        aggregate.value.clone()
    } else {
        None
    };

    CellRelease {
        key: aggregate.key.clone(),
        status,
        reasons,
        data_complete: aggregate.data_complete,
        completeness_bp: aggregate.completeness_bp,
        counts: CoarseCounts::from_counts(counts, policy),
        value,
        epsilon,
    }
}

fn push_threshold_reasons(
    reasons: &mut Vec<ReasonCode>,
    counts: &CellCounts,
    policy: &AggregationPolicy,
) {
    if counts.tenants < policy.min_tenants {
        reasons.push(ReasonCode::BelowMinimumTenants {
            actual: counts.tenants,
            required: policy.min_tenants,
        });
    }
    if counts.observations < policy.min_observations {
        reasons.push(ReasonCode::BelowMinimumObservations {
            actual: counts.observations,
            required: policy.min_observations,
        });
    }
    if counts.sources < policy.min_sources {
        reasons.push(ReasonCode::BelowMinimumSources {
            actual: counts.sources,
            required: policy.min_sources,
        });
    }
}

// ---------------------------------------------------------------- budget

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BudgetError {
    #[error("unknown epsilon budget entry for {owner} / {family:?}")]
    MissingEntry { owner: String, family: DataFamily },
    #[error("epsilon budget exhausted: requested {requested}, limit {limit}, used {used}")]
    Exhausted {
        requested: Epsilon,
        limit: Epsilon,
        used: Epsilon,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub owner: String,
    pub family: DataFamily,
    pub limit: Epsilon,
    pub used: Epsilon,
}

impl LedgerEntry {
    pub fn remaining(&self) -> Epsilon {
        self.limit.saturating_sub(self.used)
    }
}

#[derive(Clone, Debug, Default)]
pub struct BudgetBook {
    entries: BTreeMap<(String, DataFamily), LedgerEntry>,
}

impl BudgetBook {
    pub fn ensure(&mut self, owner: &str, family: DataFamily, limit: Epsilon) -> &mut LedgerEntry {
        self.entries
            .entry((owner.to_string(), family))
            .or_insert_with(|| LedgerEntry {
                owner: owner.to_string(),
                family,
                limit,
                used: Epsilon::ZERO,
            })
    }

    pub fn used(&self, owner: &str, family: DataFamily) -> Epsilon {
        self.entries
            .get(&(owner.to_string(), family))
            .map_or(Epsilon::ZERO, |entry| entry.used)
    }

    pub fn remaining(&self, owner: &str, family: DataFamily) -> Epsilon {
        self.entries
            .get(&(owner.to_string(), family))
            .map_or(Epsilon::ZERO, LedgerEntry::remaining)
    }

    pub fn consume(
        &mut self,
        owner: &str,
        family: DataFamily,
        amount: Epsilon,
    ) -> Result<Epsilon, BudgetError> {
        let entry = self
            .entries
            .get_mut(&(owner.to_string(), family))
            .ok_or_else(|| BudgetError::MissingEntry {
                owner: owner.to_string(),
                family,
            })?;
        if amount > entry.remaining() {
            return Err(BudgetError::Exhausted {
                requested: amount,
                limit: entry.limit,
                used: entry.used,
            });
        }
        entry.used = entry.used.saturating_add(amount);
        Ok(entry.used)
    }

    pub fn entries_for(&self, owner: &str) -> Vec<LedgerEntry> {
        let mut entries: Vec<LedgerEntry> = self
            .entries
            .iter()
            .filter(|((entry_owner, _), _)| entry_owner == owner)
            .map(|(_, entry)| entry.clone())
            .collect();
        entries.sort_by_key(|entry| entry.family);
        entries
    }
}

// ---------------------------------------------------------------- releases

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseRequest {
    pub owner: String,
    pub buckets: Vec<AggregateKey>,
    pub idempotency_key: String,
    pub as_of: DateTime<Utc>,
}

impl ReleaseRequest {
    pub fn new(
        owner: impl Into<String>,
        buckets: Vec<AggregateKey>,
        idempotency_key: impl Into<String>,
        as_of: DateTime<Utc>,
    ) -> Self {
        Self {
            owner: owner.into(),
            buckets,
            idempotency_key: idempotency_key.into(),
            as_of,
        }
    }

    pub fn one(
        bucket: AggregateKey,
        idempotency_key: impl Into<String>,
        as_of: DateTime<Utc>,
    ) -> Self {
        Self::new("intel-reader", vec![bucket], idempotency_key, as_of)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSummary {
    pub confirmed: u32,
    pub hypothesis: u32,
    pub insufficient_data: u32,
    pub suppressed: u32,
}

impl ReleaseSummary {
    pub fn from_cells(cells: &[CellRelease]) -> Self {
        let mut summary = Self::default();
        for cell in cells {
            match cell.status {
                ReleaseStatus::Confirmed => summary.confirmed += 1,
                ReleaseStatus::Hypothesis => summary.hypothesis += 1,
                ReleaseStatus::InsufficientData => summary.insufficient_data += 1,
                ReleaseStatus::Suppressed => summary.suppressed += 1,
            }
        }
        summary
    }

    pub fn total(&self) -> u32 {
        self.confirmed + self.hypothesis + self.insufficient_data + self.suppressed
    }

    pub fn all_confirmed(&self) -> bool {
        self.total() > 0 && self.confirmed == self.total()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseResponse {
    pub release_id: String,
    pub owner: String,
    pub idempotency_key: String,
    pub scope: &'static str,
    pub as_of: DateTime<Utc>,
    pub cells: Vec<CellRelease>,
    pub epsilon_used: Epsilon,
    pub budget_entries: Vec<LedgerEntry>,
    pub summary: ReleaseSummary,
    pub data_complete: bool,
    pub methodology: &'static str,
}

impl ReleaseResponse {
    pub fn worst_status(&self) -> ReleaseStatus {
        self.cells
            .iter()
            .map(|cell| cell.status)
            .fold(ReleaseStatus::Confirmed, ReleaseStatus::worst)
    }
}

#[derive(Clone, Debug)]
struct RecordedRelease {
    fingerprint: String,
    response: ReleaseResponse,
}

pub struct IntelligenceService {
    policy: AggregationPolicy,
    observations: BTreeMap<(String, String), Observation>,
    opt_ins: Vec<OptIn>,
    budget: BudgetBook,
    releases: BTreeMap<(String, String), RecordedRelease>,
}

impl IntelligenceService {
    pub fn new(policy: AggregationPolicy, opt_ins: Vec<OptIn>) -> Result<Self, DomainError> {
        policy.validate()?;
        Ok(Self {
            policy,
            observations: BTreeMap::new(),
            opt_ins,
            budget: BudgetBook::default(),
            releases: BTreeMap::new(),
        })
    }

    pub fn policy(&self) -> &AggregationPolicy {
        &self.policy
    }

    pub fn observation_count(&self) -> usize {
        self.observations.len()
    }

    pub fn budget_entries(&self, owner: &str) -> Vec<LedgerEntry> {
        self.budget.entries_for(owner)
    }

    pub fn submit(&mut self, observation: Observation) -> SubmitOutcome {
        match self.observations.get(&observation_key(&observation)) {
            Some(existing) if existing == &observation => SubmitOutcome::Duplicate {
                observation_id: existing.observation_id().to_string(),
            },
            Some(existing) => SubmitOutcome::Conflict {
                existing_id: existing.observation_id().to_string(),
                reason: "idempotency key reused with different content".to_string(),
            },
            None => {
                self.observations
                    .insert(observation_key(&observation), observation.clone());
                SubmitOutcome::Accepted {
                    observation_id: observation.observation_id().to_string(),
                }
            }
        }
    }

    /// Batch submission is atomic: any invalid or conflicting item rejects the
    /// whole batch without partial mutations. Identical replays inside or
    /// outside the batch are duplicates, never additional rows.
    pub fn submit_batch(&mut self, observations: &[Observation]) -> BatchOutcome {
        let mut accepted: Vec<String> = Vec::new();
        let mut duplicates: Vec<String> = Vec::new();
        let mut invalid: Vec<(String, String)> = Vec::new();
        let mut conflicts: Vec<(String, String)> = Vec::new();
        let mut pending: Vec<Observation> = Vec::new();
        let mut pending_index: BTreeMap<(String, String), usize> = BTreeMap::new();

        for observation in observations {
            if let Err(error) = observation.validate() {
                invalid.push((observation.idempotency_key.clone(), error.to_string()));
                continue;
            }
            let key = observation_key(observation);
            if let Some(existing) = self.observations.get(&key) {
                if existing == observation {
                    duplicates.push(observation.idempotency_key.clone());
                } else {
                    conflicts.push((
                        observation.idempotency_key.clone(),
                        "idempotency key reused with different content".to_string(),
                    ));
                }
                continue;
            }
            if let Some(index) = pending_index.get(&key) {
                if pending[*index] == *observation {
                    duplicates.push(observation.idempotency_key.clone());
                } else {
                    conflicts.push((
                        observation.idempotency_key.clone(),
                        "idempotency key reused with different content within batch".to_string(),
                    ));
                }
                continue;
            }
            pending_index.insert(key, pending.len());
            pending.push(observation.clone());
        }

        if !invalid.is_empty() || !conflicts.is_empty() {
            return BatchOutcome {
                accepted: Vec::new(),
                duplicates,
                invalid,
                conflicts,
            };
        }

        for observation in pending {
            self.observations
                .insert(observation_key(&observation), observation.clone());
            accepted.push(observation.observation_id().to_string());
        }

        BatchOutcome {
            accepted,
            duplicates,
            invalid,
            conflicts,
        }
    }

    /// Aggregate, evaluate, budget-allocate in deterministic bucket order, and
    /// record the release. Replaying the same owner/key/request returns the
    /// stored response and consumes no additional epsilon.
    pub fn release(&mut self, request: &ReleaseRequest) -> Result<ReleaseResponse, DomainError> {
        if request.owner.trim().is_empty() {
            return Err(DomainError::Validation(
                "owner must not be empty".to_string(),
            ));
        }
        if request.idempotency_key.trim().is_empty() {
            return Err(DomainError::Validation(
                "idempotency_key must not be empty".to_string(),
            ));
        }
        if request.buckets.is_empty() {
            return Err(DomainError::Validation(
                "buckets must not be empty".to_string(),
            ));
        }

        let fingerprint = request.fingerprint(&self.policy);
        let stored_fingerprint = fingerprint.clone();
        let release_key = (request.owner.clone(), request.idempotency_key.clone());
        if let Some(record) = self.releases.get(&release_key) {
            if record.fingerprint != fingerprint {
                return Err(DomainError::Conflict(
                    "idempotency key reused for a different release".to_string(),
                ));
            }
            return Ok(record.response.clone());
        }

        let context = NetworkContext::new(&self.policy, &self.opt_ins, request.as_of);
        let observations: Vec<Observation> = self.observations.values().cloned().collect();
        let aggregates = aggregate_network(&observations, &context);
        let mut by_key: BTreeMap<AggregateKey, Aggregate> = aggregates
            .into_iter()
            .map(|aggregate| (aggregate.key.clone(), aggregate))
            .collect();
        for bucket in &request.buckets {
            by_key
                .entry(bucket.clone())
                .or_insert_with(|| empty_aggregate(bucket));
        }

        let mut cells: Vec<Aggregate> = request
            .buckets
            .iter()
            .filter_map(|bucket| by_key.get(bucket).cloned())
            .collect();
        cells.sort_by(|left, right| left.key.cmp(&right.key));

        for family in cells.iter().map(|cell| cell.key.family) {
            self.budget
                .ensure(&request.owner, family, self.policy.budget_limit);
        }

        let mut released_cells: Vec<CellRelease> = Vec::with_capacity(cells.len());
        let mut epsilon_used = Epsilon::ZERO;
        for cell in &cells {
            let mut released = evaluate_aggregate(cell, &self.policy);
            if released.is_published() {
                let remaining = self.budget.remaining(&request.owner, cell.key.family);
                if remaining >= released.epsilon {
                    self.budget
                        .consume(&request.owner, cell.key.family, released.epsilon)
                        .map_err(|error| match error {
                            BudgetError::Exhausted {
                                requested,
                                limit,
                                used,
                            } => DomainError::GuardFailed(format!(
                                "epsilon budget exhausted: requested {requested}, limit {limit}, used {used}"
                            )),
                            BudgetError::MissingEntry { owner, family } => DomainError::Validation(
                                format!("missing epsilon budget entry for {owner} / {family:?}"),
                            ),
                        })?;
                    epsilon_used = epsilon_used.saturating_add(released.epsilon);
                } else {
                    released.status = ReleaseStatus::Suppressed;
                    released.value = None;
                    released.epsilon = Epsilon::ZERO;
                    released.reasons.push(ReasonCode::BudgetExhausted {
                        requested: self.policy.epsilon_per_cell,
                        remaining,
                    });
                }
            }
            released_cells.push(released);
        }

        let summary = ReleaseSummary::from_cells(&released_cells);
        let data_complete = released_cells.iter().all(|cell| cell.data_complete);

        let mut raw = fingerprint;
        for cell in &released_cells {
            raw.push('\u{1f}');
            raw.push_str(&cell.key.to_string());
            raw.push_str(cell.status.as_str());
            raw.push_str(&cell.epsilon.thousandths().to_string());
            if let Some(value) = &cell.value {
                raw.push_str(&value.to_string());
            }
        }
        let release_id = format!("rel_{:016x}", fnv1a(&raw));

        let response = ReleaseResponse {
            release_id,
            owner: request.owner.clone(),
            idempotency_key: request.idempotency_key.clone(),
            scope: "network_aggregate",
            as_of: request.as_of,
            cells: released_cells,
            epsilon_used,
            budget_entries: self.budget.entries_for(&request.owner),
            summary,
            data_complete,
            methodology: INTELLIGENCE_METHODOLOGY,
        };
        self.releases.insert(
            release_key,
            RecordedRelease {
                fingerprint: stored_fingerprint,
                response: response.clone(),
            },
        );
        Ok(response)
    }
}

/// Idempotency is scoped to the tenant that produced the observation. A key
/// reused by a different tenant is a different observation, never a duplicate.
fn observation_key(observation: &Observation) -> (String, String) {
    (
        observation.tenant_id.clone(),
        observation.idempotency_key.clone(),
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitOutcome {
    Accepted { observation_id: String },
    Duplicate { observation_id: String },
    Conflict { existing_id: String, reason: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchOutcome {
    pub accepted: Vec<String>,
    pub duplicates: Vec<String>,
    pub invalid: Vec<(String, String)>,
    pub conflicts: Vec<(String, String)>,
}

impl BatchOutcome {
    pub fn has_errors(&self) -> bool {
        !self.invalid.is_empty() || !self.conflicts.is_empty()
    }
}

impl ReleaseRequest {
    fn fingerprint(&self, policy: &AggregationPolicy) -> String {
        let mut buckets: Vec<&AggregateKey> = self.buckets.iter().collect();
        buckets.sort();
        let mut raw = format!(
            "{}|{}|{}",
            policy.policy_fingerprint(),
            self.as_of.to_rfc3339(),
            self.owner
        );
        for bucket in buckets {
            raw.push('\u{1f}');
            raw.push_str(&bucket.to_string());
        }
        raw
    }
}

// ---------------------------------------------------------------- simulator

fn fixture_utc(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .unwrap_or_else(|error| panic!("invalid fixture timestamp {value}: {error}"))
        .with_timezone(&Utc)
}

fn fixture_date(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).expect("valid fixture date")
}

fn fixture_opt_in(
    tenant_id: &str,
    family: DataFamily,
    scope_id: &str,
    consent_ref: &str,
    granted_at: &str,
    revoked_at: Option<&str>,
) -> OptIn {
    OptIn::new(
        tenant_id,
        family,
        scope_id,
        consent_ref,
        fixture_utc(granted_at),
        revoked_at.map(fixture_utc),
    )
    .expect("valid fixture opt-in")
}

#[derive(Clone)]
enum PriceFixtureSharing {
    Network {
        scope_id: String,
        consent_prefix: String,
    },
    Consentless {
        scope_id: String,
    },
}

/// Deterministic fixture builder for synthetic price observations. The nine
/// parameters describe the scenario (tenants, volume, base price, period,
/// consent/scope, sharing mode) rather than one observation.
#[allow(clippy::too_many_arguments)]
fn synthetic_price_observations(
    tenants: &[&str],
    observations_per_tenant: u32,
    base_price_minor: i64,
    currency: &str,
    entity_key: &str,
    start: NaiveDate,
    end: NaiveDate,
    observed_at: &str,
    sharing: PriceFixtureSharing,
) -> Result<Vec<Observation>, DomainError> {
    let mut observations = Vec::new();
    for (tenant_index, tenant) in tenants.iter().enumerate() {
        let source = if tenant_index % 2 == 0 {
            "agent-a"
        } else {
            "agent-b"
        };
        let tenant_sharing = match &sharing {
            PriceFixtureSharing::Network {
                scope_id,
                consent_prefix,
            } => SharingScope::Network {
                consent_ref: format!("{consent_prefix}-{tenant}"),
                scope_id: scope_id.clone(),
            },
            PriceFixtureSharing::Consentless { scope_id } => SharingScope::Network {
                consent_ref: format!("missing-{tenant}"),
                scope_id: scope_id.clone(),
            },
        };
        for offset in 0..observations_per_tenant {
            let price = base_price_minor + tenant_index as i64 * 1_000 + offset as i64 * 100;
            observations.push(
                ObservationDraft::new(*tenant, source, format!("{tenant}-{entity_key}-{offset}"))
                    .price(price, currency)?
                    .entity_type("category")
                    .entity_key(entity_key)
                    .region("EU")
                    .basis("FOB")
                    .period(start, end)
                    .observed_at_rfc3339(observed_at)?
                    .visibility(Visibility::Shared)
                    .sharing_scope(tenant_sharing.clone())
                    .build()?,
            );
        }
    }
    Ok(observations)
}

pub fn synthetic_price_opt_ins(
    tenants: &[&str],
    family: DataFamily,
    scope_id: &str,
    consent_prefix: &str,
) -> Vec<OptIn> {
    tenants
        .iter()
        .map(|tenant| {
            fixture_opt_in(
                tenant,
                family,
                scope_id,
                &format!("{consent_prefix}-{tenant}"),
                "2026-01-01T00:00:00Z",
                None,
            )
        })
        .collect()
}

pub fn synthetic_price_key(entity_key: &str, month: &str, currency: &str) -> AggregateKey {
    AggregateKey {
        family: DataFamily::PriceBand,
        metric: Metric::Price,
        entity_type: "category".to_string(),
        entity_key: entity_key.to_string(),
        region: Some("EU".to_string()),
        period_bucket: month.to_string(),
        currency: normalize_currency(currency).ok(),
        basis: Some("FOB".to_string()),
    }
}

fn strict_policy() -> AggregationPolicy {
    AggregationPolicy {
        min_tenants: 3,
        min_observations: 6,
        min_sources: 2,
        max_contributions_per_tenant: 5,
        max_tenant_value_share_bp: 5_000,
        min_hypothesis_completeness_bp: 5_000,
        epsilon_per_cell: Epsilon::from_thousandths(100),
        budget_limit: Epsilon::from_thousandths(1_000),
    }
}

fn sparse_policy() -> AggregationPolicy {
    AggregationPolicy {
        min_observations: 10,
        ..strict_policy()
    }
}

fn budget_policy() -> AggregationPolicy {
    AggregationPolicy {
        epsilon_per_cell: Epsilon::from_thousandths(150),
        budget_limit: Epsilon::from_thousandths(250),
        ..strict_policy()
    }
}

#[derive(Clone, Debug)]
pub struct Fixture {
    pub name: String,
    pub observations: Vec<Observation>,
    pub opt_ins: Vec<OptIn>,
    pub policy: AggregationPolicy,
    pub as_of: DateTime<Utc>,
    pub buckets: Vec<AggregateKey>,
    pub expected: Vec<(String, ReleaseStatus)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimulatorChecks {
    pub replay_adds_no_duplicates: bool,
    pub deterministic_ordering: bool,
    pub suppression_never_publishes_value: bool,
    pub budget_not_overspent: bool,
    pub every_bucket_released_once: bool,
    pub reasons_present: bool,
    pub expected_statuses_met: bool,
    pub passed: bool,
}

#[derive(Clone, Debug)]
pub struct SimulationReport {
    pub name: String,
    pub accepted: usize,
    pub replay_duplicates: usize,
    pub conflicts: usize,
    pub releases: Vec<ReleaseResponse>,
    pub budget_entries: Vec<LedgerEntry>,
    pub checks: SimulatorChecks,
}

impl Fixture {
    /// Run the fixture end to end: submit, replay the exact same batch, release
    /// every bucket, and re-run with reversed input order to prove deterministic
    /// ordering and replay safety.
    pub fn run(&self) -> SimulationReport {
        let mut service = IntelligenceService::new(self.policy.clone(), self.opt_ins.clone())
            .expect("fixture policy is valid");
        let first = service.submit_batch(&self.observations);
        let replay = service.submit_batch(&self.observations);

        let requests: Vec<ReleaseRequest> = self
            .buckets
            .iter()
            .enumerate()
            .map(|(index, bucket)| {
                ReleaseRequest::new(
                    "sim-consumer",
                    vec![bucket.clone()],
                    format!("sim-{}-{}", self.name, index),
                    self.as_of,
                )
            })
            .collect();
        let releases: Vec<ReleaseResponse> = requests
            .iter()
            .map(|request| service.release(request).expect("fixture release"))
            .collect();

        let mut reversed_service =
            IntelligenceService::new(self.policy.clone(), self.opt_ins.clone())
                .expect("fixture policy is valid");
        let reversed_input: Vec<Observation> = self.observations.iter().rev().cloned().collect();
        let reversed = reversed_service.submit_batch(&reversed_input);
        let reversed_releases: Vec<ReleaseResponse> = requests
            .iter()
            .map(|request| reversed_service.release(request).expect("fixture release"))
            .collect();

        let replay_adds_no_duplicates = first.accepted.len() == self.observations.len()
            && replay.accepted.is_empty()
            && replay.duplicates.len() == self.observations.len()
            && replay.conflicts.is_empty()
            && service.observation_count() == self.observations.len();
        let deterministic_ordering = releases == reversed_releases
            && reversed.accepted.len() == self.observations.len()
            && reversed.duplicates.is_empty();
        let suppression_never_publishes_value = releases
            .iter()
            .flat_map(|release| release.cells.iter())
            .all(|cell| cell.is_published() || cell.value.is_none());
        let budget_not_overspent = service
            .budget_entries("sim-consumer")
            .iter()
            .all(|entry| entry.used <= entry.limit);
        let every_bucket_released_once = releases.len() == self.buckets.len()
            && releases.iter().zip(&self.buckets).all(|(release, bucket)| {
                release.cells.len() == 1 && release.cells[0].key == *bucket
            });
        let reasons_present = releases
            .iter()
            .flat_map(|release| release.cells.iter())
            .all(|cell| !cell.reasons.is_empty());
        let expected_statuses_met =
            self.expected
                .iter()
                .zip(&releases)
                .all(|(expected, release)| {
                    release.cells.len() == 1
                        && release.cells[0].key.to_string() == *expected.0
                        && release.cells[0].status == expected.1
                });
        let passed = replay_adds_no_duplicates
            && deterministic_ordering
            && suppression_never_publishes_value
            && budget_not_overspent
            && every_bucket_released_once
            && reasons_present
            && expected_statuses_met;

        SimulationReport {
            name: self.name.clone(),
            accepted: first.accepted.len(),
            replay_duplicates: replay.duplicates.len(),
            conflicts: first.conflicts.len() + replay.conflicts.len(),
            releases,
            budget_entries: service.budget_entries("sim-consumer"),
            checks: SimulatorChecks {
                replay_adds_no_duplicates,
                deterministic_ordering,
                suppression_never_publishes_value,
                budget_not_overspent,
                every_bucket_released_once,
                reasons_present,
                expected_statuses_met,
                passed,
            },
        }
    }
}

impl SimulationReport {
    pub fn cell(&self, bucket: &str) -> Option<&CellRelease> {
        self.releases.iter().find_map(|release| {
            release
                .cells
                .iter()
                .find(|cell| cell.key.to_string() == bucket)
        })
    }
}

/// A small deterministic fixture set covering confirmed, suppressed,
/// insufficient-data, partial-data, budget-exhausted, privacy-exclusion, and
/// replay cases. No production data and no network access.
pub fn sample_fixtures() -> Result<Vec<Fixture>, DomainError> {
    let oct_start = fixture_date(2026, 10, 1);
    let oct_end = fixture_date(2026, 10, 31);
    let jan_start = fixture_date(2026, 1, 1);
    let jan_end = fixture_date(2026, 1, 31);
    let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
    let scope = "network-eu";
    let network = PriceFixtureSharing::Network {
        scope_id: scope.to_string(),
        consent_prefix: "consent".to_string(),
    };
    let mut fixtures = Vec::new();

    let confirmed_observations = synthetic_price_observations(
        &tenants,
        3,
        100_000,
        "USD",
        "cat.fasteners",
        oct_start,
        oct_end,
        "2026-10-15T12:00:00Z",
        network.clone(),
    )?;
    let confirmed_opt_ins =
        synthetic_price_opt_ins(&tenants, DataFamily::PriceBand, scope, "consent");
    let confirmed_bucket = synthetic_price_key("cat.fasteners", "2026-10", "USD");
    fixtures.push(Fixture {
        name: "confirmed_price_band".to_string(),
        observations: confirmed_observations.clone(),
        opt_ins: confirmed_opt_ins.clone(),
        policy: strict_policy(),
        as_of: fixture_utc("2026-11-15T00:00:00Z"),
        buckets: vec![confirmed_bucket.clone()],
        expected: vec![(confirmed_bucket.to_string(), ReleaseStatus::Confirmed)],
    });

    fixtures.push(Fixture {
        name: "idempotent_replay".to_string(),
        observations: confirmed_observations,
        opt_ins: confirmed_opt_ins,
        policy: strict_policy(),
        as_of: fixture_utc("2026-11-15T00:00:00Z"),
        buckets: vec![confirmed_bucket],
        expected: vec![(
            synthetic_price_key("cat.fasteners", "2026-10", "USD").to_string(),
            ReleaseStatus::Confirmed,
        )],
    });

    let small_observations = synthetic_price_observations(
        &["s1", "s2"],
        4,
        100_000,
        "USD",
        "cat.fasteners",
        oct_start,
        oct_end,
        "2026-10-15T12:00:00Z",
        network.clone(),
    )?;
    let small_opt_ins =
        synthetic_price_opt_ins(&["s1", "s2"], DataFamily::PriceBand, scope, "consent");
    let small_bucket = synthetic_price_key("cat.fasteners", "2026-10", "USD");
    fixtures.push(Fixture {
        name: "suppressed_small_cell".to_string(),
        observations: small_observations,
        opt_ins: small_opt_ins,
        policy: strict_policy(),
        as_of: fixture_utc("2026-11-15T00:00:00Z"),
        buckets: vec![small_bucket.clone()],
        expected: vec![(small_bucket.to_string(), ReleaseStatus::Suppressed)],
    });

    let sparse_observations = synthetic_price_observations(
        &["u1", "u2", "u3", "u4"],
        2,
        100_000,
        "USD",
        "cat.fasteners",
        oct_start,
        oct_end,
        "2026-10-15T12:00:00Z",
        network.clone(),
    )?;
    let consentless = synthetic_price_observations(
        &["u5"],
        2,
        100_000,
        "USD",
        "cat.fasteners",
        oct_start,
        oct_end,
        "2026-10-15T12:00:00Z",
        PriceFixtureSharing::Consentless {
            scope_id: scope.to_string(),
        },
    )?;
    let mut sparse_observations = sparse_observations;
    sparse_observations.extend(consentless);
    let sparse_opt_ins = synthetic_price_opt_ins(
        &["u1", "u2", "u3", "u4"],
        DataFamily::PriceBand,
        scope,
        "consent",
    );
    let sparse_bucket = synthetic_price_key("cat.fasteners", "2026-10", "USD");
    fixtures.push(Fixture {
        name: "insufficient_observations".to_string(),
        observations: sparse_observations,
        opt_ins: sparse_opt_ins,
        policy: sparse_policy(),
        as_of: fixture_utc("2026-11-15T00:00:00Z"),
        buckets: vec![sparse_bucket.clone()],
        expected: vec![(sparse_bucket.to_string(), ReleaseStatus::InsufficientData)],
    });

    let partial_observations = synthetic_price_observations(
        &tenants,
        3,
        100_000,
        "USD",
        "cat.fasteners",
        jan_start,
        jan_end,
        "2026-01-15T12:00:00Z",
        network.clone(),
    )?;
    let partial_opt_ins =
        synthetic_price_opt_ins(&tenants, DataFamily::PriceBand, scope, "consent");
    let partial_bucket = synthetic_price_key("cat.fasteners", "2026-01", "USD");
    fixtures.push(Fixture {
        name: "hypothesis_partial_data".to_string(),
        observations: partial_observations,
        opt_ins: partial_opt_ins,
        policy: strict_policy(),
        as_of: fixture_utc("2026-01-16T00:00:00Z"),
        buckets: vec![partial_bucket.clone()],
        expected: vec![(partial_bucket.to_string(), ReleaseStatus::Hypothesis)],
    });

    let fasteners = synthetic_price_observations(
        &tenants,
        3,
        100_000,
        "USD",
        "cat.fasteners",
        oct_start,
        oct_end,
        "2026-10-15T12:00:00Z",
        network.clone(),
    )?;
    let packaging = synthetic_price_observations(
        &tenants,
        3,
        120_000,
        "USD",
        "cat.packaging",
        oct_start,
        oct_end,
        "2026-10-15T12:00:00Z",
        network.clone(),
    )?;
    let mut budget_observations = fasteners;
    budget_observations.extend(packaging);
    let budget_opt_ins = synthetic_price_opt_ins(&tenants, DataFamily::PriceBand, scope, "consent");
    let fasteners_key = synthetic_price_key("cat.fasteners", "2026-10", "USD");
    let packaging_key = synthetic_price_key("cat.packaging", "2026-10", "USD");
    fixtures.push(Fixture {
        name: "budget_exhausted".to_string(),
        observations: budget_observations,
        opt_ins: budget_opt_ins,
        policy: budget_policy(),
        as_of: fixture_utc("2026-11-15T00:00:00Z"),
        buckets: vec![fasteners_key.clone(), packaging_key.clone()],
        expected: vec![
            (fasteners_key.to_string(), ReleaseStatus::Confirmed),
            (packaging_key.to_string(), ReleaseStatus::Suppressed),
        ],
    });

    let mut private_observations = synthetic_price_observations(
        &tenants,
        3,
        100_000,
        "USD",
        "cat.fasteners",
        oct_start,
        oct_end,
        "2026-10-15T12:00:00Z",
        network.clone(),
    )?;
    for offset in 0..3 {
        private_observations.push(
            ObservationDraft::new("private-t", "agent-a", format!("private-t-{offset}"))
                .price(999_999_999, "USD")
                .expect("valid fixture price")
                .entity_type("category")
                .entity_key("cat.fasteners")
                .region("EU")
                .basis("FOB")
                .period(oct_start, oct_end)
                .observed_at_rfc3339("2026-10-15T12:00:00Z")
                .expect("valid fixture timestamp")
                .private()
                .build()
                .expect("valid private fixture observation"),
        );
    }
    let private_opt_ins =
        synthetic_price_opt_ins(&tenants, DataFamily::PriceBand, scope, "consent");
    let private_bucket = synthetic_price_key("cat.fasteners", "2026-10", "USD");
    fixtures.push(Fixture {
        name: "private_not_aggregated".to_string(),
        observations: private_observations,
        opt_ins: private_opt_ins,
        policy: strict_policy(),
        as_of: fixture_utc("2026-11-15T00:00:00Z"),
        buckets: vec![private_bucket.clone()],
        expected: vec![(private_bucket.to_string(), ReleaseStatus::Confirmed)],
    });

    Ok(fixtures)
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
    }

    fn utc(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap_or_else(|error| panic!("invalid timestamp {value}: {error}"))
            .with_timezone(&Utc)
    }

    fn test_policy() -> AggregationPolicy {
        AggregationPolicy {
            min_tenants: 3,
            min_observations: 6,
            min_sources: 2,
            max_contributions_per_tenant: 5,
            max_tenant_value_share_bp: 5_000,
            min_hypothesis_completeness_bp: 5_000,
            epsilon_per_cell: Epsilon::from_thousandths(100),
            budget_limit: Epsilon::from_thousandths(1_000),
        }
    }

    fn sparse_test_policy() -> AggregationPolicy {
        AggregationPolicy {
            min_observations: 10,
            ..test_policy()
        }
    }

    fn capped_test_policy(cap: u32) -> AggregationPolicy {
        AggregationPolicy {
            max_contributions_per_tenant: cap,
            ..test_policy()
        }
    }

    fn opt_in(
        tenant: &str,
        family: DataFamily,
        scope: &str,
        consent: &str,
        granted: &str,
        revoked: Option<&str>,
    ) -> OptIn {
        OptIn::new(
            tenant,
            family,
            scope,
            consent,
            utc(granted),
            revoked.map(utc),
        )
        .expect("valid opt-in")
    }

    fn opt_ins_for(tenants: &[&str], family: DataFamily, scope: &str, prefix: &str) -> Vec<OptIn> {
        tenants
            .iter()
            .map(|tenant| {
                opt_in(
                    tenant,
                    family,
                    scope,
                    &format!("{prefix}-{tenant}"),
                    "2026-01-01T00:00:00Z",
                    None,
                )
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn price_row_in(
        entity_key: &str,
        tenant: &str,
        source: &str,
        key: impl Into<String>,
        price: i64,
        start: NaiveDate,
        end: NaiveDate,
        observed: &str,
        sharing: SharingScope,
    ) -> Observation {
        ObservationDraft::new(tenant, source, key)
            .price(price, "USD")
            .expect("valid price")
            .entity_type("category")
            .entity_key(entity_key)
            .region("EU")
            .basis("FOB")
            .period(start, end)
            .observed_at_rfc3339(observed)
            .expect("valid timestamp")
            .visibility(Visibility::Shared)
            .sharing_scope(sharing)
            .build()
            .expect("valid observation")
    }

    #[allow(clippy::too_many_arguments)]
    fn price_row(
        tenant: &str,
        source: &str,
        key: impl Into<String>,
        price: i64,
        start: NaiveDate,
        end: NaiveDate,
        observed: &str,
        sharing: SharingScope,
    ) -> Observation {
        price_row_in(
            "cat.fasteners",
            tenant,
            source,
            key,
            price,
            start,
            end,
            observed,
            sharing,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn contact_price_row(
        tenant: &str,
        source: &str,
        key: impl Into<String>,
        price: i64,
        start: NaiveDate,
        end: NaiveDate,
        observed: &str,
        consent: &str,
        scope: &str,
    ) -> Observation {
        ObservationDraft::new(tenant, source, key)
            .price(price, "USD")
            .expect("valid price")
            .entity_type("category")
            .entity_key("cat.fasteners")
            .region("EU")
            .basis("FOB")
            .period(start, end)
            .observed_at_rfc3339(observed)
            .expect("valid timestamp")
            .visibility(Visibility::Shared)
            .contact(true)
            .network(consent, scope)
            .build()
            .expect("valid contact observation")
    }

    #[allow(clippy::too_many_arguments)]
    fn price_rows_for(
        entity_key: &str,
        tenants: &[&str],
        per_tenant: u32,
        base: i64,
        start: NaiveDate,
        end: NaiveDate,
        observed: &str,
        consent_prefix: &str,
        scope: &str,
    ) -> Vec<Observation> {
        let mut rows = Vec::new();
        for (tenant_index, tenant) in tenants.iter().enumerate() {
            let source = if tenant_index % 2 == 0 {
                "agent-a"
            } else {
                "agent-b"
            };
            for offset in 0..per_tenant {
                rows.push(price_row_in(
                    entity_key,
                    tenant,
                    source,
                    format!("{tenant}-{entity_key}-{offset}"),
                    base + tenant_index as i64 * 1_000 + offset as i64 * 100,
                    start,
                    end,
                    observed,
                    SharingScope::Network {
                        consent_ref: format!("{consent_prefix}-{tenant}"),
                        scope_id: scope.to_string(),
                    },
                ));
            }
        }
        rows
    }

    #[allow(clippy::too_many_arguments)]
    fn price_rows(
        tenants: &[&str],
        per_tenant: u32,
        base: i64,
        start: NaiveDate,
        end: NaiveDate,
        observed: &str,
        consent_prefix: &str,
        scope: &str,
    ) -> Vec<Observation> {
        price_rows_for(
            "cat.fasteners",
            tenants,
            per_tenant,
            base,
            start,
            end,
            observed,
            consent_prefix,
            scope,
        )
    }

    fn aggregate_for(
        observations: &[Observation],
        opt_ins: &[OptIn],
        policy: &AggregationPolicy,
        as_of: DateTime<Utc>,
    ) -> Aggregate {
        let context = NetworkContext::new(policy, opt_ins, as_of);
        let aggregates = aggregate_network(observations, &context);
        assert_eq!(aggregates.len(), 1, "expected exactly one bucket");
        aggregates.into_iter().next().expect("one aggregate")
    }

    fn release_for(
        observations: &[Observation],
        buckets: &[AggregateKey],
        opt_ins: &[OptIn],
        policy: &AggregationPolicy,
        as_of: DateTime<Utc>,
        idempotency_key: &str,
    ) -> ReleaseResponse {
        let mut service =
            IntelligenceService::new(policy.clone(), opt_ins.to_vec()).expect("valid policy");
        let outcome = service.submit_batch(observations);
        assert!(
            outcome.accepted.len() + outcome.duplicates.len() == observations.len(),
            "unexpected batch outcome: {outcome:?}"
        );
        assert!(outcome.invalid.is_empty(), "unexpected invalid rows");
        assert!(outcome.conflicts.is_empty(), "unexpected conflicts");
        service
            .release(&ReleaseRequest::new(
                "intel-reader",
                buckets.to_vec(),
                idempotency_key,
                as_of,
            ))
            .expect("valid release")
    }

    fn release_one(
        observations: &[Observation],
        opt_ins: &[OptIn],
        policy: &AggregationPolicy,
        as_of: DateTime<Utc>,
        idempotency_key: &str,
    ) -> ReleaseResponse {
        let bucket = aggregate_key(&observations[0]);
        release_for(
            observations,
            &[bucket],
            opt_ins,
            policy,
            as_of,
            idempotency_key,
        )
    }

    fn release_bucket(
        bucket: AggregateKey,
        opt_ins: &[OptIn],
        policy: &AggregationPolicy,
        as_of: DateTime<Utc>,
        idempotency_key: &str,
    ) -> ReleaseResponse {
        let mut service =
            IntelligenceService::new(policy.clone(), opt_ins.to_vec()).expect("valid policy");
        service
            .release(&ReleaseRequest::one(bucket, idempotency_key, as_of))
            .expect("valid release")
    }

    fn has_reason(cell: &CellRelease, expected: ReasonCode) -> bool {
        cell.reasons.contains(&expected)
    }

    #[test]
    fn confirmed_cell_releases_median_and_iqr() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let observations = price_rows(
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let policy = test_policy();
        let as_of = utc("2026-11-15T00:00:00Z");

        let aggregate = aggregate_for(&observations, &opt_ins, &policy, as_of);
        assert_eq!(aggregate.received_observations, 18);
        assert_eq!(aggregate.counts.observations, 18);
        assert_eq!(aggregate.counts.tenants, 6);
        assert_eq!(aggregate.counts.sources, 2);
        assert_eq!(aggregate.completeness_bp, 10_000);
        assert!(aggregate.data_complete);
        assert!(!aggregate.overflow);

        let response = release_one(&observations, &opt_ins, &policy, as_of, "release-confirmed");
        let cell = &response.cells[0];
        assert_eq!(cell.status, ReleaseStatus::Confirmed);
        assert!(has_reason(cell, ReasonCode::DataComplete));
        assert_eq!(cell.epsilon, Epsilon::from_thousandths(100));
        assert_eq!(response.summary.confirmed, 1);
        assert!(response.data_complete);
        assert!(cell.counts.all_exact());

        let value = cell.value.as_ref().expect("confirmed value");
        let AggregateValue::Money {
            sum,
            median,
            low,
            high,
            ..
        } = value
        else {
            panic!("expected a money aggregate");
        };
        let mut expected_values: Vec<i64> = (0..6)
            .flat_map(|tenant| {
                (0..3).map(move |offset| 100_000 + tenant as i64 * 1_000 + offset as i64 * 100)
            })
            .collect();
        expected_values.sort_unstable();
        assert_eq!(sum.minor_units, expected_values.iter().sum::<i64>());
        assert_eq!(*median, expected_values[8]);
        assert_eq!(*low, expected_values[4]);
        assert_eq!(*high, expected_values[13]);
        assert_eq!(sum.currency, "USD");
    }

    #[test]
    fn threshold_failure_below_tenants_is_suppressed() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["s1", "s2"];
        let observations = price_rows(
            &tenants,
            4,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let policy = test_policy();
        let as_of = utc("2026-11-15T00:00:00Z");

        let aggregate = aggregate_for(&observations, &opt_ins, &policy, as_of);
        assert_eq!(aggregate.counts.tenants, 2);
        assert_eq!(aggregate.counts.observations, 8);

        let response = release_one(&observations, &opt_ins, &policy, as_of, "release-small");
        let cell = &response.cells[0];
        assert_eq!(cell.status, ReleaseStatus::Suppressed);
        assert!(has_reason(
            cell,
            ReasonCode::BelowMinimumTenants {
                actual: 2,
                required: 3,
            }
        ));
        assert!(cell.value.is_none());
        assert_eq!(cell.epsilon, Epsilon::ZERO);
        assert!(cell.data_complete);
        assert_eq!(cell.counts.observations, CoarseCount::Exact(8));
        assert_eq!(
            cell.counts.tenants,
            CoarseCount::BelowMinimum { threshold: 3 }
        );
        assert!(!cell.counts.all_exact());
    }

    #[test]
    fn threshold_failure_below_observations_is_insufficient() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["u1", "u2", "u3", "u4"];
        let observations = price_rows(
            &tenants,
            2,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let policy = sparse_test_policy();
        let as_of = utc("2026-11-15T00:00:00Z");

        let aggregate = aggregate_for(&observations, &opt_ins, &policy, as_of);
        assert_eq!(aggregate.counts.tenants, 4);
        assert_eq!(aggregate.counts.observations, 8);

        let response = release_one(&observations, &opt_ins, &policy, as_of, "release-sparse");
        let cell = &response.cells[0];
        assert_eq!(cell.status, ReleaseStatus::InsufficientData);
        assert!(has_reason(
            cell,
            ReasonCode::BelowMinimumObservations {
                actual: 8,
                required: 10,
            }
        ));
        assert!(cell.value.is_none());
        assert_eq!(cell.epsilon, Epsilon::ZERO);
        assert!(cell.data_complete);
    }

    #[test]
    fn no_observations_is_insufficient_with_reason() {
        let bucket = synthetic_price_key("cat.empty", "2026-10", "USD");
        let response = release_bucket(
            bucket.clone(),
            &[],
            &test_policy(),
            utc("2026-11-15T00:00:00Z"),
            "release-empty",
        );
        let cell = &response.cells[0];
        assert_eq!(cell.status, ReleaseStatus::InsufficientData);
        assert!(has_reason(cell, ReasonCode::NoObservations));
        assert_eq!(
            cell.counts.observations,
            CoarseCount::BelowMinimum { threshold: 6 }
        );
        assert_eq!(
            cell.counts.tenants,
            CoarseCount::BelowMinimum { threshold: 3 }
        );
        assert_eq!(
            cell.counts.sources,
            CoarseCount::BelowMinimum { threshold: 2 }
        );
        assert!(cell.value.is_none());
        assert_eq!(cell.epsilon, Epsilon::ZERO);
        assert!(!cell.data_complete);
    }

    #[test]
    fn private_and_consentless_observations_are_excluded() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let network = price_rows(
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let private_rows: Vec<Observation> = (0..3)
            .map(|offset| {
                price_row(
                    "private-t",
                    "agent-a",
                    format!("private-{offset}"),
                    999_999_999,
                    start,
                    end,
                    "2026-10-15T12:00:00Z",
                    SharingScope::Private,
                )
            })
            .collect();
        let consentless_rows: Vec<Observation> = (0..3)
            .map(|offset| {
                price_row(
                    "no-consent",
                    "agent-b",
                    format!("noconsent-{offset}"),
                    500_000,
                    start,
                    end,
                    "2026-10-15T12:00:00Z",
                    SharingScope::Network {
                        consent_ref: "missing-consent".to_string(),
                        scope_id: "network-eu".to_string(),
                    },
                )
            })
            .collect();
        let mut observations = network;
        observations.extend(private_rows);
        observations.extend(consentless_rows);

        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let policy = test_policy();
        let as_of = utc("2026-11-15T00:00:00Z");

        let aggregate = aggregate_for(&observations, &opt_ins, &policy, as_of);
        assert_eq!(aggregate.received_observations, 24);
        assert_eq!(aggregate.counts.observations, 18);
        assert_eq!(aggregate.counts.tenants, 6);
        assert_eq!(aggregate.excluded.private, 3);
        assert_eq!(aggregate.excluded.no_consent, 3);

        let response = release_one(&observations, &opt_ins, &policy, as_of, "release-privacy");
        let cell = &response.cells[0];
        assert_eq!(cell.status, ReleaseStatus::Confirmed);

        let network_only = price_rows(
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let network_aggregate = aggregate_for(&network_only, &opt_ins, &policy, as_of);
        let AggregateValue::Money { sum, .. } = cell.value.as_ref().unwrap() else {
            panic!("expected money aggregate");
        };
        let AggregateValue::Money {
            sum: network_sum, ..
        } = network_aggregate.value.as_ref().unwrap()
        else {
            panic!("expected money aggregate");
        };
        assert_eq!(sum.minor_units, network_sum.minor_units);
    }

    #[test]
    fn revoked_opt_in_excludes_observations() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let active = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let revoked = ["r1", "r2", "r3"];
        let mut observations = price_rows(
            &active,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        observations.extend(price_rows(
            &revoked,
            3,
            200_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "revoked",
            "network-eu",
        ));

        let mut opt_ins = opt_ins_for(&active, DataFamily::PriceBand, "network-eu", "consent");
        opt_ins.extend(opt_ins_for(
            &revoked,
            DataFamily::PriceBand,
            "network-eu",
            "revoked",
        ));
        for entry in &mut opt_ins {
            if entry.tenant_id.starts_with('r') {
                entry.revoked_at = Some(utc("2026-10-01T00:00:00Z"));
            }
        }

        let policy = test_policy();
        let as_of = utc("2026-11-15T00:00:00Z");
        let aggregate = aggregate_for(&observations, &opt_ins, &policy, as_of);
        assert_eq!(aggregate.counts.tenants, 6);
        assert_eq!(aggregate.counts.observations, 18);
        assert_eq!(aggregate.excluded.no_consent, 9);

        let response = release_one(&observations, &opt_ins, &policy, as_of, "release-revoked");
        assert_eq!(response.cells[0].status, ReleaseStatus::Confirmed);
    }

    #[test]
    fn inferred_public_observation_is_rejected() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let inferred = ObservationDraft::new("t1", "agent-a", "t1-public")
            .price(120_000, "USD")
            .expect("valid price")
            .entity_type("category")
            .entity_key("cat.fasteners")
            .region("EU")
            .basis("FOB")
            .period(start, end)
            .observed_at_rfc3339("2026-10-15T12:00:00Z")
            .expect("valid timestamp")
            .network("consent-t1", "network-eu")
            .visibility(Visibility::Public)
            .inferred(true)
            .build();
        assert!(matches!(inferred, Err(DomainError::InferredNotPublic)));

        // Review does not override the inferred-not-public rule.
        let reviewed_inferred = ObservationDraft::new("t1", "agent-a", "t1-public")
            .price(120_000, "USD")
            .expect("valid price")
            .entity_type("category")
            .entity_key("cat.fasteners")
            .region("EU")
            .basis("FOB")
            .period(start, end)
            .observed_at_rfc3339("2026-10-15T12:00:00Z")
            .expect("valid timestamp")
            .network("consent-t1", "network-eu")
            .visibility(Visibility::Public)
            .inferred(true)
            .reviewed_public(true)
            .build();
        assert!(matches!(
            reviewed_inferred,
            Err(DomainError::InferredNotPublic)
        ));

        // Public without review is rejected even when not inferred.
        let unreviewed = ObservationDraft::new("t1", "agent-a", "t1-public")
            .price(120_000, "USD")
            .expect("valid price")
            .entity_type("category")
            .entity_key("cat.fasteners")
            .region("EU")
            .basis("FOB")
            .period(start, end)
            .observed_at_rfc3339("2026-10-15T12:00:00Z")
            .expect("valid timestamp")
            .network("consent-t1", "network-eu")
            .visibility(Visibility::Public)
            .build();
        assert!(matches!(unreviewed, Err(DomainError::Validation(_))));

        // Reviewed public is constructible and network-eligible.
        let reviewed = ObservationDraft::new("t1", "agent-a", "t1-public")
            .price(120_000, "USD")
            .expect("valid price")
            .entity_type("category")
            .entity_key("cat.fasteners")
            .region("EU")
            .basis("FOB")
            .period(start, end)
            .observed_at_rfc3339("2026-10-15T12:00:00Z")
            .expect("valid timestamp")
            .network("consent-t1", "network-eu")
            .visibility(Visibility::Public)
            .reviewed_public(true)
            .build()
            .expect("reviewed public observation");
        let opt_ins = opt_ins_for(&["t1"], DataFamily::PriceBand, "network-eu", "consent");
        let policy = test_policy();
        let context = NetworkContext::new(&policy, &opt_ins, utc("2026-11-15T00:00:00Z"));
        assert!(context.is_eligible(&reviewed));
    }

    #[test]
    fn contact_public_is_rejected_and_contacts_are_excluded() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let mut observations = price_rows(
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let contact_rows: Vec<Observation> = (0..3)
            .map(|offset| {
                contact_price_row(
                    "c1",
                    "agent-a",
                    format!("contact-{offset}"),
                    250_000 + offset as i64 * 100,
                    start,
                    end,
                    "2026-10-15T12:00:00Z",
                    "consent-c1",
                    "network-eu",
                )
            })
            .collect();
        observations.extend(contact_rows);

        let err = ObservationDraft::new("c2", "agent-a", "c2-public")
            .price(100_000, "USD")
            .expect("valid price")
            .entity_type("category")
            .entity_key("cat.fasteners")
            .region("EU")
            .basis("FOB")
            .period(start, end)
            .observed_at_rfc3339("2026-10-15T12:00:00Z")
            .expect("valid timestamp")
            .network("consent-c2", "network-eu")
            .visibility(Visibility::Public)
            .contact(true)
            .build();
        assert!(matches!(err, Err(DomainError::ContactVisibilityCap)));

        let mut opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        opt_ins.push(opt_in(
            "c1",
            DataFamily::PriceBand,
            "network-eu",
            "consent-c1",
            "2026-01-01T00:00:00Z",
            None,
        ));

        let policy = test_policy();
        let as_of = utc("2026-11-15T00:00:00Z");
        let aggregate = aggregate_for(&observations, &opt_ins, &policy, as_of);
        assert_eq!(aggregate.counts.observations, 18);
        assert_eq!(aggregate.counts.tenants, 6);
        assert_eq!(aggregate.excluded.contacts, 3);
        assert_eq!(aggregate.received_observations, 21);
    }

    #[test]
    fn idempotent_replay_adds_no_duplicate_or_epsilon() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let observations = price_rows(
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let policy = test_policy();
        let as_of = utc("2026-11-15T00:00:00Z");

        let mut service =
            IntelligenceService::new(policy.clone(), opt_ins.clone()).expect("valid policy");
        let first_batch = service.submit_batch(&observations);
        assert_eq!(first_batch.accepted.len(), observations.len());
        assert!(first_batch.duplicates.is_empty());

        let replay = service.submit_batch(&observations);
        assert!(replay.accepted.is_empty());
        assert_eq!(replay.duplicates.len(), observations.len());
        assert!(replay.conflicts.is_empty());
        assert_eq!(service.observation_count(), observations.len());

        assert!(matches!(
            service.submit(observations[0].clone()),
            SubmitOutcome::Duplicate { .. }
        ));

        let bucket = aggregate_key(&observations[0]);
        let request = ReleaseRequest::one(bucket, "release-replay", as_of);
        let first = service.release(&request).expect("first release");
        let second = service.release(&request).expect("replayed release");
        assert_eq!(first.release_id, second.release_id);
        assert_eq!(first.epsilon_used, second.epsilon_used);
        assert_eq!(first.cells.len(), 1);
        assert_eq!(second.cells[0].status, ReleaseStatus::Confirmed);
        assert_eq!(service.budget_entries("intel-reader"), first.budget_entries);
    }

    #[test]
    fn batch_conflict_is_atomic() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let observations = price_rows(
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let conflicting = price_row(
            tenants[0],
            "agent-a",
            "t1-cat.fasteners-0",
            999_999,
            start,
            end,
            "2026-10-15T12:00:00Z",
            SharingScope::Network {
                consent_ref: "consent-t1".to_string(),
                scope_id: "network-eu".to_string(),
            },
        );
        let mut batch = observations.clone();
        batch.push(conflicting);

        let mut service =
            IntelligenceService::new(test_policy(), Vec::new()).expect("valid policy");
        let outcome = service.submit_batch(&batch);
        assert!(outcome.has_errors());
        assert!(outcome.accepted.is_empty());
        assert!(!outcome.conflicts.is_empty());
        assert_eq!(service.observation_count(), 0);
    }

    #[test]
    fn conflict_with_existing_content_does_not_overwrite() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let observations = price_rows(
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let mut service =
            IntelligenceService::new(test_policy(), opt_ins.clone()).expect("valid policy");
        let first_batch = service.submit_batch(&observations);
        assert_eq!(first_batch.accepted.len(), observations.len());

        let conflicting = price_row(
            tenants[0],
            "agent-a",
            "t1-cat.fasteners-0",
            999_999,
            start,
            end,
            "2026-10-15T12:00:00Z",
            SharingScope::Network {
                consent_ref: "consent-t1".to_string(),
                scope_id: "network-eu".to_string(),
            },
        );
        assert!(matches!(
            service.submit(conflicting),
            SubmitOutcome::Conflict { .. }
        ));
        assert_eq!(service.observation_count(), observations.len());

        let aggregate = aggregate_for(
            &observations,
            &opt_ins,
            &test_policy(),
            utc("2026-11-15T00:00:00Z"),
        );
        let AggregateValue::Money { sum, .. } = aggregate.value.unwrap() else {
            panic!("expected money aggregate");
        };
        assert_eq!(
            sum.minor_units,
            18 * 100_000 + 1000 * (0..6).sum::<i64>() * 3 + 100 * (0..3).sum::<i64>() * 6
        );
    }

    #[test]
    fn superseded_observation_is_excluded() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let mut observations = price_rows(
            &tenants,
            2,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let old = observations[0].clone();
        let old_id = old.observation_id().to_string();
        let correction = ObservationDraft::new(tenants[0], "agent-a", "t1-correction")
            .price(200_000, "USD")
            .expect("valid price")
            .entity_type("category")
            .entity_key("cat.fasteners")
            .region("EU")
            .basis("FOB")
            .period(start, end)
            .observed_at_rfc3339("2026-10-16T12:00:00Z")
            .expect("valid timestamp")
            .visibility(Visibility::Shared)
            .network("consent-t1", "network-eu")
            .supersedes(old_id)
            .build()
            .expect("valid correction");
        observations.push(correction);

        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let policy = test_policy();
        let as_of = utc("2026-11-15T00:00:00Z");
        let aggregate = aggregate_for(&observations, &opt_ins, &policy, as_of);
        assert_eq!(aggregate.received_observations, 13);
        assert_eq!(aggregate.excluded.superseded, 1);
        assert_eq!(aggregate.counts.observations, 12);
        assert_eq!(aggregate.counts.tenants, 6);
    }

    #[test]
    fn retracted_observation_is_excluded() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let mut observations = price_rows(
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let retracted = ObservationDraft::new("t2", "agent-b", "t2-retracted")
            .price(999_999, "USD")
            .expect("valid price")
            .entity_type("category")
            .entity_key("cat.fasteners")
            .region("EU")
            .basis("FOB")
            .period(start, end)
            .observed_at_rfc3339("2026-10-15T12:00:00Z")
            .expect("valid timestamp")
            .visibility(Visibility::Shared)
            .network("consent-t2", "network-eu")
            .retracted(true)
            .build()
            .expect("valid retracted observation");
        observations.push(retracted);

        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let policy = test_policy();
        let as_of = utc("2026-11-15T00:00:00Z");
        let aggregate = aggregate_for(&observations, &opt_ins, &policy, as_of);
        assert_eq!(aggregate.received_observations, 19);
        assert_eq!(aggregate.excluded.retracted, 1);
        assert_eq!(aggregate.counts.observations, 18);
        assert_eq!(aggregate.counts.tenants, 6);
    }

    #[test]
    fn contribution_cap_limits_tenant_contribution() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let mut observations: Vec<Observation> = (0..6)
            .map(|offset| {
                price_row(
                    "t1",
                    "agent-a",
                    format!("t1-{offset}"),
                    1_000,
                    start,
                    end,
                    "2026-10-15T12:00:00Z",
                    SharingScope::Network {
                        consent_ref: "consent-t1".to_string(),
                        scope_id: "network-eu".to_string(),
                    },
                )
            })
            .collect();
        for tenant in ["t2", "t3", "t4"] {
            let source = if tenant == "t2" || tenant == "t4" {
                "agent-b"
            } else {
                "agent-a"
            };
            observations.push(price_row(
                tenant,
                source,
                format!("{tenant}-0"),
                2_000,
                start,
                end,
                "2026-10-15T12:00:00Z",
                SharingScope::Network {
                    consent_ref: format!("consent-{tenant}"),
                    scope_id: "network-eu".to_string(),
                },
            ));
        }
        let opt_ins = opt_ins_for(
            &["t1", "t2", "t3", "t4"],
            DataFamily::PriceBand,
            "network-eu",
            "consent",
        );
        let policy = capped_test_policy(3);
        let as_of = utc("2026-11-15T00:00:00Z");

        let aggregate = aggregate_for(&observations, &opt_ins, &policy, as_of);
        assert_eq!(aggregate.capped_observations, 3);
        assert_eq!(aggregate.counts.observations, 6);
        assert_eq!(aggregate.counts.tenants, 4);
        assert_eq!(aggregate.counts.sources, 2);

        let response = release_one(&observations, &opt_ins, &policy, as_of, "release-cap");
        let cell = &response.cells[0];
        assert_eq!(cell.status, ReleaseStatus::Confirmed);
        let AggregateValue::Money { sum, .. } = cell.value.as_ref().unwrap() else {
            panic!("expected money aggregate");
        };
        assert_eq!(sum.minor_units, 3 * 1_000 + 3 * 2_000);
    }

    #[test]
    fn dominant_tenant_is_suppressed() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let mut observations: Vec<Observation> = (0..4)
            .map(|offset| {
                price_row(
                    "t1",
                    "agent-a",
                    format!("t1-{offset}"),
                    900,
                    start,
                    end,
                    "2026-10-15T12:00:00Z",
                    SharingScope::Network {
                        consent_ref: "consent-t1".to_string(),
                        scope_id: "network-eu".to_string(),
                    },
                )
            })
            .collect();
        for (tenant, price) in [("t2", 50), ("t3", 50)] {
            observations.push(price_row(
                tenant,
                "agent-b",
                format!("{tenant}-0"),
                price,
                start,
                end,
                "2026-10-15T12:00:00Z",
                SharingScope::Network {
                    consent_ref: format!("consent-{tenant}"),
                    scope_id: "network-eu".to_string(),
                },
            ));
        }
        let opt_ins = opt_ins_for(
            &["t1", "t2", "t3"],
            DataFamily::PriceBand,
            "network-eu",
            "consent",
        );
        let policy = test_policy();
        let as_of = utc("2026-11-15T00:00:00Z");

        let aggregate = aggregate_for(&observations, &opt_ins, &policy, as_of);
        assert_eq!(aggregate.counts.observations, 6);
        assert_eq!(aggregate.counts.tenants, 3);
        assert!(aggregate.max_tenant_share_bp > policy.max_tenant_value_share_bp);

        let response = release_one(&observations, &opt_ins, &policy, as_of, "release-dominant");
        let cell = &response.cells[0];
        assert_eq!(cell.status, ReleaseStatus::Suppressed);
        assert!(has_reason(
            cell,
            ReasonCode::DominantContributor {
                max_share_bp: aggregate.max_tenant_share_bp,
                max_allowed_bp: 5_000,
            }
        ));
        assert!(cell.value.is_none());
        assert_eq!(cell.epsilon, Epsilon::ZERO);
    }

    #[test]
    fn deterministic_ordering_for_shuffled_inputs() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let observations = price_rows(
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let policy = test_policy();
        let as_of = utc("2026-11-15T00:00:00Z");

        let mut reversed = observations.clone();
        reversed.reverse();
        let mut rotated = observations.clone();
        rotated.rotate_left(7);

        let aggregate_forward = aggregate_for(&observations, &opt_ins, &policy, as_of);
        let aggregate_reversed = aggregate_for(&reversed, &opt_ins, &policy, as_of);
        let aggregate_rotated = aggregate_for(&rotated, &opt_ins, &policy, as_of);
        assert_eq!(aggregate_forward, aggregate_reversed);
        assert_eq!(aggregate_forward, aggregate_rotated);

        let forward = release_one(&observations, &opt_ins, &policy, as_of, "order-forward");
        let reversed_release = release_one(&reversed, &opt_ins, &policy, as_of, "order-reverse");
        let rotated_release = release_one(&rotated, &opt_ins, &policy, as_of, "order-rotate");
        assert_eq!(forward.release_id, reversed_release.release_id);
        assert_eq!(forward.cells, reversed_release.cells);
        assert_eq!(forward.epsilon_used, reversed_release.epsilon_used);
        assert_eq!(forward.release_id, rotated_release.release_id);
        assert_eq!(forward.cells, rotated_release.cells);
        assert_eq!(forward.epsilon_used, rotated_release.epsilon_used);
        assert_eq!(forward.cells[0].key, aggregate_forward.key);
    }

    #[test]
    fn budget_exhaustion_suppresses_later_cells_without_overspending() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let fasteners = price_rows_for(
            "cat.fasteners",
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let packaging = price_rows_for(
            "cat.packaging",
            &tenants,
            3,
            120_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let mut observations = fasteners;
        observations.extend(packaging);

        let mut opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        opt_ins.extend(opt_ins_for(
            &["t1", "t2", "t3", "t4", "t5", "t6"],
            DataFamily::PriceBand,
            "network-eu",
            "consent",
        ));

        let policy = AggregationPolicy {
            epsilon_per_cell: Epsilon::from_thousandths(150),
            budget_limit: Epsilon::from_thousandths(250),
            ..test_policy()
        };
        let buckets = vec![
            synthetic_price_key("cat.fasteners", "2026-10", "USD"),
            synthetic_price_key("cat.packaging", "2026-10", "USD"),
        ];
        let as_of = utc("2026-11-15T00:00:00Z");
        let response = release_for(
            &observations,
            &buckets,
            &opt_ins,
            &policy,
            as_of,
            "release-budget",
        );

        assert_eq!(response.cells.len(), 2);
        assert_eq!(response.cells[0].key, buckets[0]);
        assert_eq!(response.cells[1].key, buckets[1]);
        assert_eq!(response.cells[0].status, ReleaseStatus::Confirmed);
        assert_eq!(response.cells[0].epsilon, Epsilon::from_thousandths(150));
        assert_eq!(response.cells[1].status, ReleaseStatus::Suppressed);
        assert!(has_reason(
            &response.cells[1],
            ReasonCode::BudgetExhausted {
                requested: Epsilon::from_thousandths(150),
                remaining: Epsilon::from_thousandths(100),
            }
        ));
        assert!(response.cells[1].value.is_none());
        assert_eq!(response.epsilon_used, Epsilon::from_thousandths(150));
        assert_eq!(response.summary.suppressed, 1);
        assert_eq!(response.summary.confirmed, 1);

        let entry = response
            .budget_entries
            .iter()
            .find(|entry| entry.family == DataFamily::PriceBand)
            .expect("budget entry");
        assert_eq!(entry.used, Epsilon::from_thousandths(150));
        assert_eq!(entry.limit, Epsilon::from_thousandths(250));
        assert!(entry.used <= entry.limit);
    }

    #[test]
    fn budget_replay_consumes_nothing_extra() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let observations = price_rows_for(
            "cat.fasteners",
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let policy = AggregationPolicy {
            epsilon_per_cell: Epsilon::from_thousandths(150),
            budget_limit: Epsilon::from_thousandths(250),
            ..test_policy()
        };
        let bucket = synthetic_price_key("cat.fasteners", "2026-10", "USD");
        let as_of = utc("2026-11-15T00:00:00Z");

        let mut service = IntelligenceService::new(policy.clone(), opt_ins).expect("valid policy");
        assert!(service.submit_batch(&observations).accepted.len() == observations.len());
        let request = ReleaseRequest::one(bucket, "budget-replay-key", as_of);
        let first = service.release(&request).expect("first release");
        let second = service.release(&request).expect("replayed release");
        assert_eq!(first.release_id, second.release_id);
        assert_eq!(first.epsilon_used, second.epsilon_used);
        assert_eq!(first.cells[0].epsilon, Epsilon::from_thousandths(150));
        assert_eq!(service.budget_entries("intel-reader"), first.budget_entries);
        assert_eq!(
            service.budget_entries("intel-reader")[0].used,
            Epsilon::from_thousandths(150)
        );
    }

    #[test]
    fn release_idempotency_key_reuse_with_different_bucket_conflicts() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let fasteners = price_rows_for(
            "cat.fasteners",
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let packaging = price_rows_for(
            "cat.packaging",
            &tenants,
            3,
            120_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let mut observations = fasteners;
        observations.extend(packaging);
        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let policy = test_policy();
        let as_of = utc("2026-11-15T00:00:00Z");

        let mut service = IntelligenceService::new(policy, opt_ins).expect("valid policy");
        assert!(service.submit_batch(&observations).accepted.len() == observations.len());
        let fasteners_key = synthetic_price_key("cat.fasteners", "2026-10", "USD");
        let packaging_key = synthetic_price_key("cat.packaging", "2026-10", "USD");

        let first = service
            .release(&ReleaseRequest::one(
                fasteners_key.clone(),
                "shared-key",
                as_of,
            ))
            .expect("first release");
        let conflict = service.release(&ReleaseRequest::one(packaging_key, "shared-key", as_of));
        assert!(matches!(conflict, Err(DomainError::Conflict(_))));
        let replay = service
            .release(&ReleaseRequest::one(
                synthetic_price_key("cat.fasteners", "2026-10", "USD"),
                "shared-key",
                as_of,
            ))
            .expect("original release still available");
        assert_eq!(first.release_id, replay.release_id);
        assert_eq!(first.epsilon_used, replay.epsilon_used);
    }

    #[test]
    fn partial_data_is_hypothesis_with_completeness() {
        let start = date(2026, 1, 1);
        let end = date(2026, 1, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let observations = price_rows(
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-01-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let policy = test_policy();
        let as_of = utc("2026-01-16T00:00:00Z");

        let aggregate = aggregate_for(&observations, &opt_ins, &policy, as_of);
        assert_eq!(aggregate.completeness_bp, 16 * 10_000 / 31);
        assert!(!aggregate.data_complete);

        let response = release_one(&observations, &opt_ins, &policy, as_of, "release-partial");
        let cell = &response.cells[0];
        assert_eq!(cell.status, ReleaseStatus::Hypothesis);
        assert!(has_reason(
            cell,
            ReasonCode::PartialData {
                completeness_bp: aggregate.completeness_bp,
            }
        ));
        assert!(!cell.data_complete);
        assert!(cell.value.is_some());
        assert_eq!(cell.epsilon, Epsilon::from_thousandths(100));
    }

    #[test]
    fn coverage_below_hypothesis_threshold_is_insufficient() {
        let start = date(2026, 1, 1);
        let end = date(2026, 1, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let observations = price_rows(
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-01-05T12:00:00Z",
            "consent",
            "network-eu",
        );
        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let policy = test_policy();
        let as_of = utc("2026-01-05T00:00:00Z");

        let aggregate = aggregate_for(&observations, &opt_ins, &policy, as_of);
        assert_eq!(aggregate.counts.observations, 18);
        assert_eq!(aggregate.counts.tenants, 6);
        assert!(aggregate.completeness_bp < policy.min_hypothesis_completeness_bp);

        let response = release_one(&observations, &opt_ins, &policy, as_of, "release-coverage");
        let cell = &response.cells[0];
        assert_eq!(cell.status, ReleaseStatus::InsufficientData);
        assert!(has_reason(
            cell,
            ReasonCode::CoverageIncomplete {
                completeness_bp: aggregate.completeness_bp,
            }
        ));
        assert!(cell.value.is_none());
        assert!(!cell.data_complete);
    }

    #[test]
    fn period_not_started_is_insufficient() {
        let start = date(2026, 1, 1);
        let end = date(2026, 1, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let observations = price_rows(
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-01-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let mut opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        for entry in &mut opt_ins {
            entry.granted_at = utc("2025-01-01T00:00:00Z");
        }
        let policy = test_policy();
        let as_of = utc("2025-12-15T00:00:00Z");

        let response = release_one(&observations, &opt_ins, &policy, as_of, "release-future");
        let cell = &response.cells[0];
        assert_eq!(cell.status, ReleaseStatus::InsufficientData);
        assert!(has_reason(cell, ReasonCode::PeriodNotStarted));
        assert!(cell.value.is_none());
        assert_eq!(cell.completeness_bp, 0);
    }

    #[test]
    fn source_threshold_failure_is_insufficient() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let mut observations: Vec<Observation> = (0..3)
            .map(|offset| {
                price_row(
                    "t1",
                    "agent-a",
                    format!("t1-{offset}"),
                    1_000,
                    start,
                    end,
                    "2026-10-15T12:00:00Z",
                    SharingScope::Network {
                        consent_ref: "consent-t1".to_string(),
                        scope_id: "network-eu".to_string(),
                    },
                )
            })
            .collect();
        for tenant in ["t2", "t3", "t4"] {
            observations.push(price_row(
                tenant,
                "agent-a",
                format!("{tenant}-0"),
                2_000,
                start,
                end,
                "2026-10-15T12:00:00Z",
                SharingScope::Network {
                    consent_ref: format!("consent-{tenant}"),
                    scope_id: "network-eu".to_string(),
                },
            ));
        }
        let opt_ins = opt_ins_for(
            &["t1", "t2", "t3", "t4"],
            DataFamily::PriceBand,
            "network-eu",
            "consent",
        );
        let policy = test_policy();
        let as_of = utc("2026-11-15T00:00:00Z");

        let aggregate = aggregate_for(&observations, &opt_ins, &policy, as_of);
        assert_eq!(aggregate.counts.observations, 6);
        assert_eq!(aggregate.counts.tenants, 4);
        assert_eq!(aggregate.counts.sources, 1);

        let response = release_one(&observations, &opt_ins, &policy, as_of, "release-sources");
        let cell = &response.cells[0];
        assert_eq!(cell.status, ReleaseStatus::InsufficientData);
        assert!(has_reason(
            cell,
            ReasonCode::BelowMinimumSources {
                actual: 1,
                required: 2,
            }
        ));
        assert!(cell.value.is_none());
    }

    #[test]
    fn coarse_counts_never_expose_small_numbers() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["s1", "s2"];
        let observations = price_rows(
            &tenants,
            4,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let response = release_one(
            &observations,
            &opt_ins,
            &test_policy(),
            utc("2026-11-15T00:00:00Z"),
            "release-coarse",
        );
        let cell = &response.cells[0];
        assert_eq!(cell.status, ReleaseStatus::Suppressed);
        assert_eq!(
            cell.counts.tenants,
            CoarseCount::BelowMinimum { threshold: 3 }
        );
        assert_eq!(cell.counts.observations, CoarseCount::Exact(8));
        assert_eq!(cell.counts.sources, CoarseCount::Exact(2));
        assert!(!cell.counts.all_exact());
        assert!(cell.value.is_none());
    }

    #[test]
    fn sample_fixtures_pass_all_checks() {
        let fixtures = sample_fixtures().expect("fixtures build");
        assert_eq!(fixtures.len(), 7);
        for fixture in &fixtures {
            let report = fixture.run();
            assert!(
                report.checks.passed,
                "fixture {} failed: {:?}",
                fixture.name, report.checks
            );
            assert_eq!(report.accepted, fixture.observations.len());
            assert_eq!(report.replay_duplicates, fixture.observations.len());
            assert_eq!(report.conflicts, 0);
            for (key, expected) in &fixture.expected {
                let cell = report.cell(key).expect("fixture bucket released");
                assert_eq!(&cell.status, expected, "fixture {}", fixture.name);
            }
        }
    }

    #[test]
    fn simulator_flags_wrong_expectation() {
        let mut fixture = sample_fixtures().expect("fixtures build").remove(0);
        fixture.expected = vec![(fixture.buckets[0].to_string(), ReleaseStatus::Suppressed)];
        let report = fixture.run();
        assert!(!report.checks.expected_statuses_met);
        assert!(!report.checks.passed);
    }

    #[test]
    fn release_json_contains_no_tenant_or_source_identifiers() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let tenants = ["t1", "t2", "t3", "t4", "t5", "t6"];
        let observations = price_rows(
            &tenants,
            3,
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            "consent",
            "network-eu",
        );
        let opt_ins = opt_ins_for(&tenants, DataFamily::PriceBand, "network-eu", "consent");
        let response = release_one(
            &observations,
            &opt_ins,
            &test_policy(),
            utc("2026-11-15T00:00:00Z"),
            "release-noids",
        );
        let json = serde_json::to_string(&response).expect("serialize release");
        for tenant in tenants {
            assert!(!json.contains(tenant), "tenant id leaked: {tenant}");
        }
        assert!(!json.contains("agent-a"));
        assert!(!json.contains("agent-b"));
        assert!(!json.contains("consent-t1"));
    }

    #[test]
    fn budget_ledger_is_per_owner_and_family() {
        let mut book = BudgetBook::default();
        book.ensure("A", DataFamily::PriceBand, Epsilon::from_thousandths(500));
        book.ensure("B", DataFamily::PriceBand, Epsilon::from_thousandths(500));
        book.ensure("A", DataFamily::Demand, Epsilon::from_thousandths(500));

        assert_eq!(
            book.consume("A", DataFamily::PriceBand, Epsilon::from_thousandths(200)),
            Ok(Epsilon::from_thousandths(200))
        );
        assert_eq!(
            book.remaining("A", DataFamily::PriceBand),
            Epsilon::from_thousandths(300)
        );
        assert_eq!(
            book.remaining("B", DataFamily::PriceBand),
            Epsilon::from_thousandths(500)
        );
        assert_eq!(
            book.remaining("A", DataFamily::Demand),
            Epsilon::from_thousandths(500)
        );
        assert!(book
            .consume("A", DataFamily::PriceBand, Epsilon::from_thousandths(400))
            .is_err());
        assert_eq!(
            book.entries_for("A"),
            vec![
                LedgerEntry {
                    owner: "A".to_string(),
                    family: DataFamily::Demand,
                    limit: Epsilon::from_thousandths(500),
                    used: Epsilon::ZERO,
                },
                LedgerEntry {
                    owner: "A".to_string(),
                    family: DataFamily::PriceBand,
                    limit: Epsilon::from_thousandths(500),
                    used: Epsilon::from_thousandths(200),
                },
            ]
        );
    }

    #[test]
    fn same_idempotency_key_in_different_tenants_is_not_a_duplicate() {
        let start = date(2026, 10, 1);
        let end = date(2026, 10, 31);
        let first = price_row(
            "t1",
            "agent-a",
            "shared-key",
            100_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            SharingScope::Network {
                consent_ref: "consent-t1".to_string(),
                scope_id: "network-eu".to_string(),
            },
        );
        let second = price_row(
            "t2",
            "agent-b",
            "shared-key",
            200_000,
            start,
            end,
            "2026-10-15T12:00:00Z",
            SharingScope::Network {
                consent_ref: "consent-t2".to_string(),
                scope_id: "network-eu".to_string(),
            },
        );
        let mut service =
            IntelligenceService::new(test_policy(), Vec::new()).expect("valid policy");
        assert!(matches!(
            service.submit(first.clone()),
            SubmitOutcome::Accepted { .. }
        ));
        assert!(matches!(
            service.submit(second.clone()),
            SubmitOutcome::Accepted { .. }
        ));
        assert_eq!(service.observation_count(), 2);
        assert_ne!(first.observation_id(), second.observation_id());

        let opt_ins = opt_ins_for(
            &["t1", "t2"],
            DataFamily::PriceBand,
            "network-eu",
            "consent",
        );
        let aggregate = aggregate_for(
            &[first, second],
            &opt_ins,
            &test_policy(),
            utc("2026-11-15T00:00:00Z"),
        );
        assert_eq!(aggregate.received_observations, 2);
        assert_eq!(aggregate.counts.tenants, 2);
    }
}
