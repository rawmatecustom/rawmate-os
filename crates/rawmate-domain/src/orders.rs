//! Phase 9 — order/fulfilment domain logic.
//!
//! Pure, deterministic domain logic for purchase orders, samples, production
//! batches, shipments, deliveries, returns/refunds, reconciliation, and
//! supplier performance. The module owns no I/O, timers, network access, or
//! runtime state: every command takes an explicit timestamp and every
//! collection is in memory.
//!
//! Invariants enforced here:
//! * A PO cannot enter production without an approved sample per line and a
//!   `ProductionRelease` approval.
//! * Shipments cannot exceed ordered quantities; allocations are append-only
//!   and over-allocation is rejected.
//! * Dispatch and return approval require buyer-side approvals bound to the
//!   exact PO revision and amount.
//! * Reconciliation rejects receipts or returns that exceed shipments, and
//!   refunds that do not equal the returned value.
//!
//! This is a domain model, not a production service: there is no persistence,
//! concurrency, authentication, or audit infrastructure here.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::common::{
    extended_minor, normalize_currency, order_totals, parse_date, parse_instant, require_non_empty,
    transition, Action, Actor, Approval, ApprovalRegistry, DomainError, DomainEvent, Entity, Money,
    NewApproval, Role, TransitionCmd,
};

// ---------------------------------------------------------------- order states

pub const ORDER_DRAFT: &str = "draft";
pub const ORDER_SENT: &str = "sent";
pub const ORDER_SAMPLE_REQUESTED: &str = "sample_requested";
pub const ORDER_SAMPLE_APPROVED: &str = "sample_approved";
pub const ORDER_IN_PRODUCTION: &str = "in_production";
pub const ORDER_SHIPPED: &str = "shipped";
pub const ORDER_DELIVERED: &str = "delivered";
pub const ORDER_CLOSED: &str = "closed";
pub const ORDER_CANCELLED: &str = "cancelled";
pub const ORDER_RETURNED: &str = "returned";

pub const SHIPMENT_PLANNED: &str = "planned";
pub const SHIPMENT_DISPATCHED: &str = "dispatched";
pub const SHIPMENT_DELIVERED: &str = "delivered";
pub const SHIPMENT_CANCELLED: &str = "cancelled";

pub const RETURN_REQUESTED: &str = "requested";
pub const RETURN_APPROVED: &str = "approved";
pub const RETURN_REFUNDED: &str = "refunded";
pub const RETURN_REJECTED: &str = "rejected";

fn is_terminal_order(state: &str) -> bool {
    matches!(state, ORDER_CLOSED | ORDER_CANCELLED)
}

// ---------------------------------------------------------------- order lines

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderLine {
    pub id: String,
    pub sku: String,
    pub description: Option<String>,
    pub quantity: i64,
    pub unit_price_minor: i64,
}

impl OrderLine {
    pub fn new(
        id: impl Into<String>,
        sku: impl Into<String>,
        quantity: i64,
        unit_price_minor: i64,
    ) -> Self {
        Self {
            id: id.into(),
            sku: sku.into(),
            description: None,
            quantity,
            unit_price_minor,
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn extended_minor(&self) -> Result<i64, DomainError> {
        extended_minor(self.quantity, self.unit_price_minor)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewOrder {
    pub id: String,
    pub supplier_id: String,
    pub buyer_id: String,
    pub currency: String,
    pub lines: Vec<OrderLine>,
    pub freight_minor: i64,
    pub tax_minor: i64,
    pub discount_minor: i64,
}

impl NewOrder {
    pub fn new(
        id: impl Into<String>,
        supplier_id: impl Into<String>,
        buyer_id: impl Into<String>,
        currency: impl Into<String>,
        lines: Vec<OrderLine>,
    ) -> Self {
        Self {
            id: id.into(),
            supplier_id: supplier_id.into(),
            buyer_id: buyer_id.into(),
            currency: currency.into(),
            lines,
            freight_minor: 0,
            tax_minor: 0,
            discount_minor: 0,
        }
    }
}

// ---------------------------------------------------------------- purchase order

#[derive(Clone, Debug)]
pub struct PurchaseOrder {
    pub id: String,
    pub supplier_id: String,
    pub buyer_id: String,
    pub currency: String,
    pub lines: Vec<OrderLine>,
    pub freight_minor: i64,
    pub tax_minor: i64,
    pub discount_minor: i64,
    pub state: String,
    pub history: Vec<crate::common::TransitionRecord>,
}

impl PurchaseOrder {
    pub fn new(spec: NewOrder, at: &str) -> Result<Self, DomainError> {
        parse_instant(at)?;
        require_non_empty(&spec.id, "order id")?;
        require_non_empty(&spec.supplier_id, "supplier id")?;
        require_non_empty(&spec.buyer_id, "buyer id")?;
        let currency = normalize_currency(&spec.currency)?;
        if spec.lines.is_empty() {
            return Err(DomainError::Validation(
                "order must have at least one line".to_string(),
            ));
        }
        let mut ids = HashSet::new();
        for line in &spec.lines {
            require_non_empty(&line.id, "order line id")?;
            require_non_empty(&line.sku, "order line sku")?;
            if !ids.insert(line.id.clone()) {
                return Err(DomainError::Conflict(format!(
                    "duplicate order line id: {}",
                    line.id
                )));
            }
            if line.quantity <= 0 {
                return Err(DomainError::Validation(format!(
                    "line {} quantity must be positive",
                    line.id
                )));
            }
            if line.unit_price_minor < 0 {
                return Err(DomainError::Validation(format!(
                    "line {} unit price must be non-negative",
                    line.id
                )));
            }
        }
        // Validate totals up front so a malformed order cannot be created.
        let _ = order_totals(
            &spec
                .lines
                .iter()
                .map(|line| (line.quantity, line.unit_price_minor))
                .collect::<Vec<_>>(),
            spec.freight_minor,
            spec.tax_minor,
            spec.discount_minor,
            &currency,
        )?;

        Ok(Self {
            id: spec.id,
            supplier_id: spec.supplier_id,
            buyer_id: spec.buyer_id,
            currency,
            lines: spec.lines,
            freight_minor: spec.freight_minor,
            tax_minor: spec.tax_minor,
            discount_minor: spec.discount_minor,
            state: ORDER_DRAFT.to_string(),
            history: Vec::new(),
        })
    }

    pub fn subtotal(&self) -> Result<Money, DomainError> {
        let lines: Vec<(i64, i64)> = self
            .lines
            .iter()
            .map(|line| (line.quantity, line.unit_price_minor))
            .collect();
        crate::common::sum_extended(&lines, &self.currency)
    }

    pub fn totals(&self) -> Result<Money, DomainError> {
        let lines: Vec<(i64, i64)> = self
            .lines
            .iter()
            .map(|line| (line.quantity, line.unit_price_minor))
            .collect();
        order_totals(
            &lines,
            self.freight_minor,
            self.tax_minor,
            self.discount_minor,
            &self.currency,
        )
    }

    pub fn line(&self, line_id: &str) -> Option<&OrderLine> {
        self.lines.iter().find(|line| line.id == line_id)
    }

    pub fn line_value(&self, line_id: &str) -> Result<i64, DomainError> {
        let line = self
            .line(line_id)
            .ok_or_else(|| DomainError::NotFound(format!("order line {line_id}")))?;
        line.extended_minor()
    }

    pub fn revision(&self) -> u32 {
        self.history.len() as u32
    }
}

impl Entity for PurchaseOrder {
    fn entity_type(&self) -> &'static str {
        "purchase_order"
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn state(&self) -> &str {
        &self.state
    }

    fn revision(&self) -> u32 {
        self.revision()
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

// ---------------------------------------------------------------- samples

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleStatus {
    Requested,
    Approved,
    Rejected,
}

impl SampleStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sample {
    pub id: String,
    pub po_id: String,
    pub line_id: String,
    pub quantity: i64,
    pub requested_by: String,
    pub status: SampleStatus,
    pub created_at: String,
    pub decided_at: Option<String>,
}

// ---------------------------------------------------------------- production

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchStatus {
    Planned,
    InProgress,
    Completed,
    Cancelled,
}

impl BatchStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProductionBatch {
    pub id: String,
    pub po_id: String,
    pub line_id: String,
    pub quantity: i64,
    pub status: BatchStatus,
    pub created_at: String,
    pub completed_at: Option<String>,
}

// ---------------------------------------------------------------- allocations/shipments

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Allocation {
    pub id: String,
    pub po_id: String,
    pub order_line_id: String,
    pub quantity: i64,
    pub shipment_id: String,
    pub at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShipmentLine {
    pub order_line_id: String,
    pub quantity: i64,
    pub unit_price_minor: i64,
}

impl ShipmentLine {
    fn new(order_line_id: String, quantity: i64, unit_price_minor: i64) -> Self {
        Self {
            order_line_id,
            quantity,
            unit_price_minor,
        }
    }

    pub fn extended_minor(&self) -> Result<i64, DomainError> {
        extended_minor(self.quantity, self.unit_price_minor)
    }
}

#[derive(Clone, Debug)]
pub struct Shipment {
    pub id: String,
    pub po_id: String,
    pub lines: Vec<ShipmentLine>,
    pub status: String,
    pub created_at: String,
    pub dispatched_at: Option<String>,
    pub delivered_at: Option<String>,
    pub history: Vec<crate::common::TransitionRecord>,
}

impl Shipment {
    pub fn revision(&self) -> u32 {
        self.history.len() as u32
    }
}

impl Entity for Shipment {
    fn entity_type(&self) -> &'static str {
        "shipment"
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn state(&self) -> &str {
        &self.status
    }

    fn revision(&self) -> u32 {
        self.revision()
    }

    fn history(&self) -> &[crate::common::TransitionRecord] {
        &self.history
    }

    fn set_state(&mut self, state: &str) {
        self.status = state.to_string();
    }

    fn push_history(&mut self, record: crate::common::TransitionRecord) {
        self.history.push(record);
    }
}

// Need the order currency for shipment values; attach it at construction time
// via a small helper rather than storing a second currency field.
impl Shipment {
    pub fn value_in(&self, currency: &str) -> Result<Money, DomainError> {
        let mut total = 0_i64;
        for line in &self.lines {
            total = total
                .checked_add(line.extended_minor()?)
                .ok_or_else(|| DomainError::Validation("shipment value overflow".to_string()))?;
        }
        Money::new(total, currency)
    }
}

// ---------------------------------------------------------------- deliveries

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivery {
    pub id: String,
    pub shipment_id: String,
    pub po_id: String,
    pub lines: Vec<ShipmentLine>,
    pub delivered_at: String,
}

// ---------------------------------------------------------------- returns

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReturnLine {
    pub order_line_id: String,
    pub quantity: i64,
    pub unit_price_minor: i64,
}

impl ReturnLine {
    fn new(order_line_id: String, quantity: i64, unit_price_minor: i64) -> Self {
        Self {
            order_line_id,
            quantity,
            unit_price_minor,
        }
    }

    pub fn extended_minor(&self) -> Result<i64, DomainError> {
        extended_minor(self.quantity, self.unit_price_minor)
    }
}

#[derive(Clone, Debug)]
pub struct ReturnRequest {
    pub id: String,
    pub po_id: String,
    pub lines: Vec<ReturnLine>,
    pub reason: String,
    pub status: String,
    pub approval_id: Option<String>,
    pub refund_minor: Option<i64>,
    pub created_at: String,
    pub decided_at: Option<String>,
    pub history: Vec<crate::common::TransitionRecord>,
}

impl ReturnRequest {
    pub fn minor_units(&self) -> Result<i64, DomainError> {
        let mut total = 0_i64;
        for line in &self.lines {
            total = total
                .checked_add(line.extended_minor()?)
                .ok_or_else(|| DomainError::Validation("return value overflow".to_string()))?;
        }
        Ok(total)
    }

    pub fn revision(&self) -> u32 {
        self.history.len() as u32
    }
}

impl Entity for ReturnRequest {
    fn entity_type(&self) -> &'static str {
        "return_request"
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn state(&self) -> &str {
        &self.status
    }

    fn revision(&self) -> u32 {
        self.revision()
    }

    fn history(&self) -> &[crate::common::TransitionRecord] {
        &self.history
    }

    fn set_state(&mut self, state: &str) {
        self.status = state.to_string();
    }

    fn push_history(&mut self, record: crate::common::TransitionRecord) {
        self.history.push(record);
    }
}

// ---------------------------------------------------------------- reconciliation

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineReconciliation {
    pub order_line_id: String,
    pub sku: String,
    pub ordered_qty: i64,
    pub shipped_qty: i64,
    pub received_qty: i64,
    pub returned_qty: i64,
    pub pending_return_qty: i64,
    pub unit_price_minor: i64,
    pub ordered_minor: i64,
    pub shipped_minor: i64,
    pub delivered_minor: i64,
    pub returned_minor: i64,
    pub open_qty: i64,
    pub open_minor: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reconciliation {
    pub po_id: String,
    pub currency: String,
    pub ordered_total: Money,
    pub subtotal: Money,
    pub freight_minor: i64,
    pub tax_minor: i64,
    pub discount_minor: i64,
    pub shipped_total: Money,
    pub delivered_total: Money,
    pub returned_total: Money,
    pub refunded_total: Money,
    pub net_minor: i64,
    pub lines: Vec<LineReconciliation>,
}

impl Reconciliation {
    pub fn net(&self) -> Money {
        Money {
            minor_units: self.net_minor,
            currency: self.currency.clone(),
        }
    }
}

fn checked_mul_i64(left: i64, right: i64, context: &str) -> Result<i64, DomainError> {
    left.checked_mul(right)
        .ok_or_else(|| DomainError::Validation(format!("{context} overflow")))
}

fn order_unit_price(order: &PurchaseOrder, line_id: &str) -> Result<i64, DomainError> {
    order
        .line(line_id)
        .map(|line| line.unit_price_minor)
        .ok_or_else(|| DomainError::NotFound(format!("order line {line_id}")))
}

/// Reconcile a PO against its shipments, deliveries, and returns.
///
/// The function rejects any data that violates the physical/financial order:
/// shipments cannot exceed ordered quantities, receipts cannot exceed
/// shipments, returns cannot exceed receipts, and a refunded return must carry
/// exactly its returned value. Freight/tax/discount are included in
/// `ordered_total` but not in per-line amounts.
pub fn reconcile(engine: &FulfillmentEngine, po_id: &str) -> Result<Reconciliation, DomainError> {
    let order = engine
        .order(po_id)
        .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")))?;
    let shipments: Vec<&Shipment> = engine.shipments_for(po_id);
    let deliveries: Vec<&Delivery> = engine.deliveries_for(po_id);
    let returns: Vec<&ReturnRequest> = engine.returns_for(po_id);

    // Snapshot prices must match the order; a mismatch means the records are
    // not reconcilable rather than silently re-pricing history.
    for shipment in &shipments {
        for line in &shipment.lines {
            let price = order_unit_price(order, &line.order_line_id)?;
            if price != line.unit_price_minor {
                return Err(DomainError::Conflict(format!(
                    "shipment {} price mismatch for line {}: {} != {}",
                    shipment.id, line.order_line_id, line.unit_price_minor, price
                )));
            }
        }
    }
    for delivery in &deliveries {
        for line in &delivery.lines {
            let price = order_unit_price(order, &line.order_line_id)?;
            if price != line.unit_price_minor {
                return Err(DomainError::Conflict(format!(
                    "delivery {} price mismatch for line {}",
                    delivery.id, line.order_line_id
                )));
            }
        }
    }
    for returned in &returns {
        for line in &returned.lines {
            let price = order_unit_price(order, &line.order_line_id)?;
            if price != line.unit_price_minor {
                return Err(DomainError::Conflict(format!(
                    "return {} price mismatch for line {}",
                    returned.id, line.order_line_id
                )));
            }
        }
    }

    let mut lines = Vec::with_capacity(order.lines.len());
    let mut shipped_total = 0_i64;
    let mut delivered_total = 0_i64;
    let mut returned_total = 0_i64;

    for order_line in &order.lines {
        let shipped_qty: i64 = shipments
            .iter()
            .flat_map(|shipment| shipment.lines.iter())
            .filter(|line| line.order_line_id == order_line.id)
            .map(|line| line.quantity)
            .sum();
        let received_qty: i64 = deliveries
            .iter()
            .flat_map(|delivery| delivery.lines.iter())
            .filter(|line| line.order_line_id == order_line.id)
            .map(|line| line.quantity)
            .sum();
        let (returned_qty, pending_return_qty) =
            returns
                .iter()
                .fold((0_i64, 0_i64), |(returned_qty, pending_qty), returned| {
                    let qty: i64 = returned
                        .lines
                        .iter()
                        .filter(|line| line.order_line_id == order_line.id)
                        .map(|line| line.quantity)
                        .sum();
                    match returned.status.as_str() {
                        RETURN_APPROVED | RETURN_REFUNDED => (returned_qty + qty, pending_qty),
                        RETURN_REQUESTED => (returned_qty, pending_qty + qty),
                        _ => (returned_qty, pending_qty),
                    }
                });

        if shipped_qty > order_line.quantity {
            return Err(DomainError::Conflict(format!(
                "over-shipment for line {}: shipped {} > ordered {}",
                order_line.id, shipped_qty, order_line.quantity
            )));
        }
        if received_qty > shipped_qty {
            return Err(DomainError::Conflict(format!(
                "over-receipt for line {}: received {} > shipped {}",
                order_line.id, received_qty, shipped_qty
            )));
        }
        if returned_qty > received_qty {
            return Err(DomainError::Conflict(format!(
                "over-return for line {}: returned {} > received {}",
                order_line.id, returned_qty, received_qty
            )));
        }

        let ordered_minor = checked_mul_i64(
            order_line.quantity,
            order_line.unit_price_minor,
            &format!("line {} ordered amount", order_line.id),
        )?;
        let shipped_minor = checked_mul_i64(
            shipped_qty,
            order_line.unit_price_minor,
            &format!("line {} shipped amount", order_line.id),
        )?;
        let delivered_minor = checked_mul_i64(
            received_qty,
            order_line.unit_price_minor,
            &format!("line {} delivered amount", order_line.id),
        )?;
        let returned_minor = checked_mul_i64(
            returned_qty,
            order_line.unit_price_minor,
            &format!("line {} returned amount", order_line.id),
        )?;
        let open_qty = order_line.quantity - shipped_qty;
        let open_minor = checked_mul_i64(
            open_qty,
            order_line.unit_price_minor,
            &format!("line {} open amount", order_line.id),
        )?;

        shipped_total = shipped_total
            .checked_add(shipped_minor)
            .ok_or_else(|| DomainError::Validation("shipped total overflow".to_string()))?;
        delivered_total = delivered_total
            .checked_add(delivered_minor)
            .ok_or_else(|| DomainError::Validation("delivered total overflow".to_string()))?;
        returned_total = returned_total
            .checked_add(returned_minor)
            .ok_or_else(|| DomainError::Validation("returned total overflow".to_string()))?;

        lines.push(LineReconciliation {
            order_line_id: order_line.id.clone(),
            sku: order_line.sku.clone(),
            ordered_qty: order_line.quantity,
            shipped_qty,
            received_qty,
            returned_qty,
            pending_return_qty,
            unit_price_minor: order_line.unit_price_minor,
            ordered_minor,
            shipped_minor,
            delivered_minor,
            returned_minor,
            open_qty,
            open_minor,
        });
    }

    let mut refunded_total = 0_i64;
    for returned in &returns {
        if returned.status != RETURN_REFUNDED {
            continue;
        }
        let expected = returned.minor_units()?;
        let actual = returned.refund_minor.ok_or_else(|| {
            DomainError::Conflict(format!("refunded return {} has no amount", returned.id))
        })?;
        if actual != expected {
            return Err(DomainError::Conflict(format!(
                "refund mismatch for return {}: recorded {} != expected {}",
                returned.id, actual, expected
            )));
        }
        refunded_total = refunded_total
            .checked_add(actual)
            .ok_or_else(|| DomainError::Validation("refunded total overflow".to_string()))?;
    }

    let ordered_total = order.totals()?;
    let subtotal = order.subtotal()?;
    let net_minor = ordered_total
        .minor_units
        .checked_sub(refunded_total)
        .ok_or_else(|| DomainError::Validation("net position underflow".to_string()))?;

    Ok(Reconciliation {
        po_id: order.id.clone(),
        currency: order.currency.clone(),
        ordered_total,
        subtotal,
        freight_minor: order.freight_minor,
        tax_minor: order.tax_minor,
        discount_minor: order.discount_minor,
        shipped_total: Money {
            minor_units: shipped_total,
            currency: order.currency.clone(),
        },
        delivered_total: Money {
            minor_units: delivered_total,
            currency: order.currency.clone(),
        },
        returned_total: Money {
            minor_units: returned_total,
            currency: order.currency.clone(),
        },
        refunded_total: Money {
            minor_units: refunded_total,
            currency: order.currency.clone(),
        },
        net_minor,
        lines,
    })
}

// ---------------------------------------------------------------- supplier performance

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryRecord {
    pub po_id: String,
    pub supplier_id: String,
    pub ordered_qty: i64,
    pub delivered_qty: i64,
    pub returned_qty: i64,
    pub scheduled_date: String,
    pub delivered_date: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupplierAssessment {
    Preferred,
    Acceptable,
    NeedsImprovement,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupplierMetrics {
    pub supplier_id: String,
    pub order_count: usize,
    pub ordered_qty: i64,
    pub delivered_qty: i64,
    pub returned_qty: i64,
    pub on_time_orders: usize,
    pub perfect_orders: usize,
    pub on_time_rate_bps: i32,
    pub fill_rate_bps: i32,
    pub return_rate_bps: i32,
    pub perfect_order_rate_bps: i32,
    pub average_lead_time_days: i64,
    pub assessment: SupplierAssessment,
}

fn bps(numerator: i64, denominator: i64) -> i32 {
    if denominator == 0 {
        return 0;
    }
    let numerator = u64::try_from(numerator.max(0)).unwrap_or(0);
    let denominator = u64::try_from(denominator.max(1)).unwrap_or(1);
    ((numerator.saturating_mul(10_000) / denominator) as i32).min(10_000)
}

fn validate_delivery_record(record: &DeliveryRecord) -> Result<(), DomainError> {
    if record.ordered_qty <= 0 {
        return Err(DomainError::Validation(format!(
            "order {} ordered quantity must be positive",
            record.po_id
        )));
    }
    if record.delivered_qty < 0 || record.delivered_qty > record.ordered_qty {
        return Err(DomainError::Validation(format!(
            "order {} delivered quantity must be between 0 and ordered",
            record.po_id
        )));
    }
    if record.returned_qty < 0 || record.returned_qty > record.delivered_qty {
        return Err(DomainError::Validation(format!(
            "order {} returned quantity must be between 0 and delivered",
            record.po_id
        )));
    }
    let scheduled = parse_date(&record.scheduled_date).map_err(|_| {
        DomainError::Validation(format!("invalid scheduled date for order {}", record.po_id))
    })?;
    let delivered = parse_date(&record.delivered_date).map_err(|_| {
        DomainError::Validation(format!("invalid delivered date for order {}", record.po_id))
    })?;
    if delivered < scheduled {
        return Err(DomainError::Validation(format!(
            "order {} delivered before scheduled date",
            record.po_id
        )));
    }
    Ok(())
}

fn metrics_for(supplier_id: &str, records: &[&DeliveryRecord]) -> SupplierMetrics {
    let order_count = records.len();
    let mut ordered_qty = 0_i64;
    let mut delivered_qty = 0_i64;
    let mut returned_qty = 0_i64;
    let mut on_time_orders = 0_usize;
    let mut perfect_orders = 0_usize;
    let mut lead_time_days = 0_i64;

    for record in records {
        ordered_qty += record.ordered_qty;
        delivered_qty += record.delivered_qty;
        returned_qty += record.returned_qty;
        let scheduled = parse_date(&record.scheduled_date).expect("validated");
        let delivered = parse_date(&record.delivered_date).expect("validated");
        if delivered <= scheduled {
            on_time_orders += 1;
        }
        lead_time_days += (delivered - scheduled).num_days();
        let perfect = record.delivered_qty == record.ordered_qty
            && record.returned_qty == 0
            && delivered <= scheduled;
        if perfect {
            perfect_orders += 1;
        }
    }

    let on_time_rate_bps = bps(on_time_orders as i64, order_count as i64);
    let fill_rate_bps = bps(delivered_qty, ordered_qty);
    let return_rate_bps = bps(returned_qty, delivered_qty);
    let perfect_order_rate_bps = bps(perfect_orders as i64, order_count as i64);
    let average_lead_time_days = lead_time_days / order_count as i64;

    let assessment =
        if perfect_order_rate_bps >= 9_000 && fill_rate_bps >= 9_500 && return_rate_bps <= 200 {
            SupplierAssessment::Preferred
        } else if perfect_order_rate_bps >= 7_000 {
            SupplierAssessment::Acceptable
        } else {
            SupplierAssessment::NeedsImprovement
        };

    SupplierMetrics {
        supplier_id: supplier_id.to_string(),
        order_count,
        ordered_qty,
        delivered_qty,
        returned_qty,
        on_time_orders,
        perfect_orders,
        on_time_rate_bps,
        fill_rate_bps,
        return_rate_bps,
        perfect_order_rate_bps,
        average_lead_time_days,
        assessment,
    }
}

/// Aggregate delivery records per supplier, sorted by supplier id.
///
/// Rates are integer basis points (0..=10_000); the average lead time is the
/// floor of the mean calendar days between scheduled and delivered dates.
pub fn supplier_performance(
    records: &[DeliveryRecord],
) -> Result<Vec<SupplierMetrics>, DomainError> {
    if records.is_empty() {
        return Err(DomainError::InsufficientData(
            "supplier performance requires at least one delivery record".to_string(),
        ));
    }
    let mut grouped: BTreeMap<String, Vec<&DeliveryRecord>> = BTreeMap::new();
    for record in records {
        validate_delivery_record(record)?;
        grouped
            .entry(record.supplier_id.clone())
            .or_default()
            .push(record);
    }
    Ok(grouped
        .into_iter()
        .map(|(supplier_id, records)| metrics_for(&supplier_id, &records))
        .collect())
}

// ---------------------------------------------------------------- ledger

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LedgerKind {
    OrderIssued,
    ShipmentDispatched,
    DeliveryReceived,
    ReturnApproved,
    RefundIssued,
}

impl LedgerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OrderIssued => "order_issued",
            Self::ShipmentDispatched => "shipment_dispatched",
            Self::DeliveryReceived => "delivery_received",
            Self::ReturnApproved => "return_approved",
            Self::RefundIssued => "refund_issued",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerEntry {
    pub seq: u64,
    pub at: String,
    pub kind: LedgerKind,
    pub order_id: String,
    pub entity_id: String,
    pub description: String,
    pub amount_minor: i64,
    pub currency: String,
    pub idempotency_key: String,
}

struct LedgerSubject<'a> {
    order_id: &'a str,
    entity_id: &'a str,
    description: String,
}

// ---------------------------------------------------------------- engine

#[derive(Clone, Debug)]
pub struct FulfillmentEngine {
    approvals: ApprovalRegistry,
    orders: HashMap<String, PurchaseOrder>,
    samples: HashMap<String, Sample>,
    batches: HashMap<String, ProductionBatch>,
    shipments: HashMap<String, Shipment>,
    deliveries: HashMap<String, Delivery>,
    returns: HashMap<String, ReturnRequest>,
    allocations: Vec<Allocation>,
    events: Vec<crate::common::DomainEvent>,
    ledger: Vec<LedgerEntry>,
    action_keys: HashMap<String, String>,
    next_seq: u64,
    next_approval_seq: u64,
}

impl Default for FulfillmentEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl FulfillmentEngine {
    pub fn new() -> Self {
        Self {
            approvals: ApprovalRegistry::new(),
            orders: HashMap::new(),
            samples: HashMap::new(),
            batches: HashMap::new(),
            shipments: HashMap::new(),
            deliveries: HashMap::new(),
            returns: HashMap::new(),
            allocations: Vec::new(),
            events: Vec::new(),
            ledger: Vec::new(),
            action_keys: HashMap::new(),
            next_seq: 0,
            next_approval_seq: 0,
        }
    }

    pub fn approvals(&self) -> &ApprovalRegistry {
        &self.approvals
    }

    pub fn orders(&self) -> Vec<&PurchaseOrder> {
        self.orders.values().collect()
    }

    pub fn shipments(&self) -> Vec<&Shipment> {
        self.shipments.values().collect()
    }

    pub fn returns(&self) -> Vec<&ReturnRequest> {
        self.returns.values().collect()
    }

    pub fn events(&self) -> &[crate::common::DomainEvent] {
        &self.events
    }

    pub fn ledger(&self) -> &[LedgerEntry] {
        &self.ledger
    }

    pub fn allocations(&self) -> &[Allocation] {
        &self.allocations
    }

    pub fn order(&self, id: &str) -> Option<&PurchaseOrder> {
        self.orders.get(id)
    }

    pub fn shipment(&self, id: &str) -> Option<&Shipment> {
        self.shipments.get(id)
    }

    pub fn return_request(&self, id: &str) -> Option<&ReturnRequest> {
        self.returns.get(id)
    }

    pub fn samples_for(&self, po_id: &str) -> Vec<&Sample> {
        self.samples
            .values()
            .filter(|sample| sample.po_id == po_id)
            .collect()
    }

    pub fn batches_for(&self, po_id: &str) -> Vec<&ProductionBatch> {
        self.batches
            .values()
            .filter(|batch| batch.po_id == po_id)
            .collect()
    }

    pub fn shipments_for(&self, po_id: &str) -> Vec<&Shipment> {
        self.shipments
            .values()
            .filter(|shipment| shipment.po_id == po_id)
            .collect()
    }

    pub fn deliveries_for(&self, po_id: &str) -> Vec<&Delivery> {
        self.deliveries
            .values()
            .filter(|delivery| delivery.po_id == po_id)
            .collect()
    }

    pub fn returns_for(&self, po_id: &str) -> Vec<&ReturnRequest> {
        self.returns
            .values()
            .filter(|returned| returned.po_id == po_id)
            .collect()
    }

    pub fn ledger_sum(&self, currency: &str, kinds: &[LedgerKind]) -> Result<i64, DomainError> {
        let mut total = 0_i64;
        for entry in &self.ledger {
            if entry.currency != currency || !kinds.contains(&entry.kind) {
                continue;
            }
            total = total
                .checked_add(entry.amount_minor)
                .ok_or_else(|| DomainError::Validation("ledger sum overflow".to_string()))?;
        }
        Ok(total)
    }

    fn push_event(&mut self, event: crate::common::DomainEvent) {
        self.events.push(event);
    }

    fn push_ledger(
        &mut self,
        at: &str,
        kind: LedgerKind,
        subject: LedgerSubject<'_>,
        amount_minor: i64,
        currency: &str,
        idempotency_key: &str,
    ) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.ledger.push(LedgerEntry {
            seq,
            at: at.to_string(),
            kind,
            order_id: subject.order_id.to_string(),
            entity_id: subject.entity_id.to_string(),
            description: subject.description,
            amount_minor,
            currency: currency.to_string(),
            idempotency_key: idempotency_key.to_string(),
        });
    }

    fn check_idempotency(&self, key: &str, entity_id: &str) -> Result<Option<()>, DomainError> {
        if key.trim().is_empty() {
            return Err(DomainError::Validation(
                "idempotency key must not be empty".to_string(),
            ));
        }
        match self.action_keys.get(key) {
            Some(existing) if existing == entity_id => Ok(Some(())),
            Some(existing) => Err(DomainError::Conflict(format!(
                "idempotency key {key} was already used for {existing}"
            ))),
            None => Ok(None),
        }
    }

    fn record_key(&mut self, key: &str, entity_id: &str) {
        self.action_keys
            .insert(key.to_string(), entity_id.to_string());
    }

    pub fn create_order(
        &mut self,
        spec: NewOrder,
        at: &str,
        idempotency_key: &str,
    ) -> Result<PurchaseOrder, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, &spec.id)? {
            return self
                .order(&spec.id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("order {}", spec.id)));
        }
        let order = PurchaseOrder::new(spec, at)?;
        let total = order.totals()?;
        self.push_ledger(
            at,
            LedgerKind::OrderIssued,
            LedgerSubject {
                order_id: &order.id,
                entity_id: &order.id,
                description: format!("PO {} created", order.id),
            },
            total.minor_units,
            &order.currency,
            idempotency_key,
        );
        self.record_key(idempotency_key, &order.id);
        self.orders.insert(order.id.clone(), order.clone());
        Ok(order)
    }

    pub fn request_po_approval(
        &mut self,
        po_id: &str,
        approver: Actor,
        expires_at: &str,
        at: &str,
    ) -> Result<Approval, DomainError> {
        let order = self
            .order(po_id)
            .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")))?
            .clone();
        let total = order.totals()?;
        let revision = order.revision();
        let requester = Actor::human(order.buyer_id, Role::Buyer);
        let id = format!("ap_{:04}", self.next_approval_seq);
        self.next_approval_seq += 1;
        let approval = self.approvals.request(NewApproval {
            id,
            action: crate::common::Action::PoSubmission,
            entity_type: "purchase_order".to_string(),
            entity_id: po_id.to_string(),
            revision,
            amount: Some(total),
            requester,
            approver,
            rationale: format!("PO issuance approval for {po_id}"),
            evidence_refs: Vec::new(),
            created_at: at.to_string(),
            expires_at: expires_at.to_string(),
        })?;
        Ok(approval)
    }

    pub fn request_approval(&mut self, request: NewApproval) -> Result<Approval, DomainError> {
        self.approvals.request(request)
    }

    pub fn decide_approval(
        &mut self,
        approval_id: &str,
        approver_id: &str,
        approved: bool,
        note: Option<&str>,
        at: &str,
    ) -> Result<Approval, DomainError> {
        self.approvals
            .decide(approval_id, approver_id, approved, note, at)
    }

    pub fn send_po(
        &mut self,
        po_id: &str,
        approval_id: &str,
        actor: &Actor,
        idempotency_key: &str,
        at: &str,
    ) -> Result<PurchaseOrder, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, po_id)? {
            return self
                .order(po_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")));
        }
        let order = self
            .order(po_id)
            .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")))?
            .clone();
        let total = order.totals()?;
        let revision = order.revision();
        let mut order = order;
        let cmd = TransitionCmd::new(idempotency_key, actor.clone(), at);
        let event = transition(
            &mut order,
            &cmd,
            ORDER_SENT,
            &[(ORDER_DRAFT, ORDER_SENT)],
            |order| {
                self.approvals.require(
                    Some(approval_id),
                    crate::common::Action::PoSubmission,
                    po_id,
                    revision,
                    Some(total.clone()),
                    at,
                )?;
                if order.state() != ORDER_DRAFT {
                    return Err(DomainError::InvalidTransition {
                        entity: "purchase_order".to_string(),
                        from: order.state().to_string(),
                        to: ORDER_SENT.to_string(),
                        reason: "order is not a draft".to_string(),
                    });
                }
                Ok(())
            },
        )?;
        if let Some(event) = event {
            self.push_event(event);
        }
        self.orders.insert(po_id.to_string(), order.clone());
        self.record_key(idempotency_key, po_id);
        Ok(order)
    }

    pub fn request_sample(
        &mut self,
        po_id: &str,
        line_id: &str,
        quantity: i64,
        sample_id: &str,
        idempotency_key: &str,
        at: &str,
    ) -> Result<Sample, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, sample_id)? {
            return self
                .samples
                .get(sample_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("sample {sample_id}")));
        }
        let mut order = self
            .order(po_id)
            .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")))?
            .clone();
        if order.state() != ORDER_SENT && order.state() != ORDER_SAMPLE_REQUESTED {
            return Err(DomainError::InvalidTransition {
                entity: "purchase_order".to_string(),
                from: order.state().to_string(),
                to: ORDER_SAMPLE_REQUESTED.to_string(),
                reason: "samples can only be requested after the PO is sent".to_string(),
            });
        }
        let line = order
            .line(line_id)
            .ok_or_else(|| DomainError::NotFound(format!("order line {line_id}")))?;
        if quantity <= 0 || quantity > line.quantity {
            return Err(DomainError::Validation(format!(
                "sample quantity for line {line_id} must be between 1 and {}",
                line.quantity
            )));
        }
        if self.samples.values().any(|sample| sample.id == sample_id) {
            return Err(DomainError::Conflict(format!(
                "sample id already exists: {sample_id}"
            )));
        }
        if self
            .samples_for(po_id)
            .iter()
            .any(|sample| sample.line_id == line_id)
        {
            return Err(DomainError::Conflict(format!(
                "line {line_id} already has a sample request"
            )));
        }
        let sample = Sample {
            id: sample_id.to_string(),
            po_id: po_id.to_string(),
            line_id: line_id.to_string(),
            quantity,
            requested_by: order.buyer_id.clone(),
            status: SampleStatus::Requested,
            created_at: at.to_string(),
            decided_at: None,
        };
        if order.state() == ORDER_SENT {
            let cmd = TransitionCmd::new(
                format!("{idempotency_key}:po"),
                Actor::human(order.buyer_id.clone(), Role::Buyer),
                at,
            );
            let event = transition(
                &mut order,
                &cmd,
                ORDER_SAMPLE_REQUESTED,
                &[(ORDER_SENT, ORDER_SAMPLE_REQUESTED)],
                |_| Ok(()),
            )?;
            if let Some(event) = event {
                self.push_event(event);
            }
        }
        self.orders.insert(po_id.to_string(), order.clone());
        self.samples.insert(sample_id.to_string(), sample.clone());
        self.record_key(idempotency_key, sample_id);
        Ok(sample)
    }

    pub fn approve_sample(
        &mut self,
        sample_id: &str,
        approver: &Actor,
        idempotency_key: &str,
        at: &str,
    ) -> Result<Sample, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, sample_id)? {
            return self
                .samples
                .get(sample_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("sample {sample_id}")));
        }
        if approver.role.is_supplier_side() {
            return Err(DomainError::NotAuthorized(
                "supplier-side actor cannot approve a sample".to_string(),
            ));
        }
        let mut sample = self
            .samples
            .get(sample_id)
            .cloned()
            .ok_or_else(|| DomainError::NotFound(format!("sample {sample_id}")))?;
        if sample.requested_by == approver.id {
            return Err(DomainError::NotAuthorized(
                "sample requester cannot approve their own sample".to_string(),
            ));
        }
        if sample.status != SampleStatus::Requested {
            return Err(DomainError::Conflict(format!(
                "sample {sample_id} is already {:?}",
                sample.status
            )));
        }
        let po_id = sample.po_id.clone();
        let mut order = self
            .order(&po_id)
            .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")))?
            .clone();
        if order.state() != ORDER_SAMPLE_REQUESTED {
            return Err(DomainError::InvalidTransition {
                entity: "purchase_order".to_string(),
                from: order.state().to_string(),
                to: ORDER_SAMPLE_APPROVED.to_string(),
                reason: "all samples must be decided before the PO can leave sample_requested"
                    .to_string(),
            });
        }
        sample.status = SampleStatus::Approved;
        sample.decided_at = Some(at.to_string());
        let mut samples: Vec<Sample> = self.samples_for(&po_id).into_iter().cloned().collect();
        if let Some(existing) = samples.iter_mut().find(|existing| existing.id == sample_id) {
            *existing = sample.clone();
        }
        let all_approved = order.lines.iter().all(|line| {
            samples
                .iter()
                .any(|sample| sample.line_id == line.id && sample.status == SampleStatus::Approved)
        });
        if all_approved {
            let cmd = TransitionCmd::new(format!("{idempotency_key}:po"), approver.clone(), at);
            let event = transition(
                &mut order,
                &cmd,
                ORDER_SAMPLE_APPROVED,
                &[(ORDER_SAMPLE_REQUESTED, ORDER_SAMPLE_APPROVED)],
                |_| Ok(()),
            )?;
            if let Some(event) = event {
                self.push_event(event);
            }
            self.orders.insert(po_id.clone(), order.clone());
        }
        self.samples.insert(sample_id.to_string(), sample.clone());
        self.record_key(idempotency_key, sample_id);
        Ok(sample)
    }

    pub fn start_production(
        &mut self,
        po_id: &str,
        approval_id: &str,
        actor: &Actor,
        idempotency_key: &str,
        at: &str,
    ) -> Result<PurchaseOrder, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, po_id)? {
            return self
                .order(po_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")));
        }
        let mut order = self
            .order(po_id)
            .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")))?
            .clone();
        let missing: Vec<&str> = order
            .lines
            .iter()
            .filter(|line| {
                !self.samples_for(po_id).iter().any(|sample| {
                    sample.line_id == line.id && sample.status == SampleStatus::Approved
                })
            })
            .map(|line| line.id.as_str())
            .collect();
        let sample_stage = matches!(
            order.state(),
            ORDER_SENT | ORDER_SAMPLE_REQUESTED | ORDER_SAMPLE_APPROVED
        );
        if sample_stage && !missing.is_empty() {
            return Err(DomainError::GuardFailed(format!(
                "missing or unapproved sample for line(s): {}",
                missing.join(", ")
            )));
        }
        if order.state() != ORDER_SAMPLE_APPROVED {
            return Err(DomainError::InvalidTransition {
                entity: "purchase_order".to_string(),
                from: order.state().to_string(),
                to: ORDER_IN_PRODUCTION.to_string(),
                reason: "samples must be approved before production".to_string(),
            });
        }
        if !missing.is_empty() {
            return Err(DomainError::GuardFailed(format!(
                "missing or unapproved sample for line(s): {}",
                missing.join(", ")
            )));
        }
        let total = order.totals()?;
        let revision = order.revision();
        let cmd = TransitionCmd::new(idempotency_key, actor.clone(), at);
        let event = transition(
            &mut order,
            &cmd,
            ORDER_IN_PRODUCTION,
            &[(ORDER_SAMPLE_APPROVED, ORDER_IN_PRODUCTION)],
            |order| {
                self.approvals.require(
                    Some(approval_id),
                    crate::common::Action::ProductionRelease,
                    po_id,
                    revision,
                    Some(total.clone()),
                    at,
                )?;
                if order.state() != ORDER_SAMPLE_APPROVED {
                    return Err(DomainError::InvalidTransition {
                        entity: "purchase_order".to_string(),
                        from: order.state().to_string(),
                        to: ORDER_IN_PRODUCTION.to_string(),
                        reason: "order is not sample approved".to_string(),
                    });
                }
                Ok(())
            },
        )?;
        let event = event.ok_or_else(|| {
            DomainError::Conflict(format!("production transition for {po_id} was a no-op"))
        })?;
        self.push_event(event);
        for line in &order.lines {
            let batch = ProductionBatch {
                id: format!("batch_{po_id}_{}", line.id),
                po_id: po_id.to_string(),
                line_id: line.id.clone(),
                quantity: line.quantity,
                status: BatchStatus::InProgress,
                created_at: at.to_string(),
                completed_at: None,
            };
            self.batches.insert(batch.id.clone(), batch);
        }
        self.orders.insert(po_id.to_string(), order.clone());
        self.record_key(idempotency_key, po_id);
        Ok(order)
    }

    pub fn complete_production(
        &mut self,
        po_id: &str,
        idempotency_key: &str,
        at: &str,
    ) -> Result<Vec<ProductionBatch>, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, po_id)? {
            return Ok(self.batches_for(po_id).into_iter().cloned().collect());
        }
        let mut batches: Vec<ProductionBatch> =
            self.batches_for(po_id).into_iter().cloned().collect();
        if batches.is_empty() {
            return Err(DomainError::GuardFailed(format!(
                "order {po_id} has no production batches"
            )));
        }
        let all_completed = batches
            .iter()
            .all(|batch| batch.status == BatchStatus::Completed);
        if all_completed {
            self.record_key(idempotency_key, po_id);
            return Ok(batches);
        }
        for batch in &mut batches {
            if matches!(batch.status, BatchStatus::InProgress | BatchStatus::Planned) {
                batch.status = BatchStatus::Completed;
                batch.completed_at = Some(at.to_string());
            } else if batch.status == BatchStatus::Cancelled {
                return Err(DomainError::Conflict(format!(
                    "batch {} is cancelled",
                    batch.id
                )));
            }
        }
        for batch in &batches {
            self.batches.insert(batch.id.clone(), batch.clone());
        }
        self.record_key(idempotency_key, po_id);
        Ok(batches)
    }

    pub fn create_shipment(
        &mut self,
        po_id: &str,
        lines: &[(String, i64)],
        shipment_id: &str,
        idempotency_key: &str,
        at: &str,
    ) -> Result<Shipment, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, shipment_id)? {
            return self
                .shipment(shipment_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("shipment {shipment_id}")));
        }
        let order = self
            .order(po_id)
            .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")))?
            .clone();
        if order.state() != ORDER_IN_PRODUCTION && order.state() != ORDER_SHIPPED {
            return Err(DomainError::InvalidTransition {
                entity: "purchase_order".to_string(),
                from: order.state().to_string(),
                to: SHIPMENT_PLANNED.to_string(),
                reason: "shipments require production or an existing shipment".to_string(),
            });
        }
        let batches = self.batches_for(po_id);
        if batches.is_empty()
            || batches
                .iter()
                .any(|batch| batch.status != BatchStatus::Completed)
        {
            return Err(DomainError::GuardFailed(format!(
                "order {po_id} has incomplete production batches"
            )));
        }
        if lines.is_empty() {
            return Err(DomainError::Validation(
                "shipment must contain at least one line".to_string(),
            ));
        }
        let mut seen = HashSet::new();
        let mut shipment_lines = Vec::with_capacity(lines.len());
        for (line_id, quantity) in lines {
            if !seen.insert(line_id.as_str()) {
                return Err(DomainError::Validation(format!(
                    "duplicate line {line_id} in shipment"
                )));
            }
            if *quantity <= 0 {
                return Err(DomainError::Validation(format!(
                    "shipment quantity for line {line_id} must be positive"
                )));
            }
            let order_line = order
                .line(line_id)
                .ok_or_else(|| DomainError::NotFound(format!("order line {line_id}")))?;
            let allocated: i64 = self
                .allocations
                .iter()
                .filter(|allocation| {
                    allocation.po_id == po_id && allocation.order_line_id == *line_id
                })
                .map(|allocation| allocation.quantity)
                .sum();
            let remaining = order_line
                .quantity
                .checked_sub(allocated)
                .ok_or_else(|| DomainError::Validation("allocation overflow".to_string()))?;
            if *quantity > remaining {
                return Err(DomainError::Conflict(format!(
                    "over-allocation for line {line_id}: requested {quantity} > remaining {remaining}"
                )));
            }
            shipment_lines.push(ShipmentLine::new(
                line_id.clone(),
                *quantity,
                order_line.unit_price_minor,
            ));
        }
        let shipment = Shipment {
            id: shipment_id.to_string(),
            po_id: po_id.to_string(),
            lines: shipment_lines,
            status: SHIPMENT_PLANNED.to_string(),
            created_at: at.to_string(),
            dispatched_at: None,
            delivered_at: None,
            history: Vec::new(),
        };
        for line in &shipment.lines {
            self.allocations.push(Allocation {
                id: format!("alloc_{shipment_id}_{}", line.order_line_id),
                po_id: po_id.to_string(),
                order_line_id: line.order_line_id.clone(),
                quantity: line.quantity,
                shipment_id: shipment_id.to_string(),
                at: at.to_string(),
            });
        }
        self.shipments
            .insert(shipment_id.to_string(), shipment.clone());
        self.record_key(idempotency_key, shipment_id);
        Ok(shipment)
    }

    pub fn dispatch_shipment(
        &mut self,
        shipment_id: &str,
        approval_id: &str,
        actor: &Actor,
        idempotency_key: &str,
        at: &str,
    ) -> Result<Shipment, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, shipment_id)? {
            return self
                .shipment(shipment_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("shipment {shipment_id}")));
        }
        let mut shipment = self
            .shipment(shipment_id)
            .ok_or_else(|| DomainError::NotFound(format!("shipment {shipment_id}")))?
            .clone();
        if shipment.status != SHIPMENT_PLANNED {
            return Err(DomainError::InvalidTransition {
                entity: "shipment".to_string(),
                from: shipment.status.clone(),
                to: SHIPMENT_DISPATCHED.to_string(),
                reason: "only planned shipments can be dispatched".to_string(),
            });
        }
        let order = self
            .order(&shipment.po_id)
            .ok_or_else(|| DomainError::NotFound(format!("order {}", shipment.po_id)))?
            .clone();
        let value = shipment.value_in(&order.currency)?;
        let revision = order.revision();
        let cmd = TransitionCmd::new(idempotency_key, actor.clone(), at);
        let event = transition(
            &mut shipment,
            &cmd,
            SHIPMENT_DISPATCHED,
            &[(SHIPMENT_PLANNED, SHIPMENT_DISPATCHED)],
            |shipment| {
                self.approvals.require(
                    Some(approval_id),
                    crate::common::Action::ShipmentDispatch,
                    &shipment.po_id,
                    revision,
                    Some(value.clone()),
                    at,
                )?;
                if shipment.status != SHIPMENT_PLANNED {
                    return Err(DomainError::InvalidTransition {
                        entity: "shipment".to_string(),
                        from: shipment.status.to_string(),
                        to: SHIPMENT_DISPATCHED.to_string(),
                        reason: "shipment is not planned".to_string(),
                    });
                }
                Ok(())
            },
        )?;
        let event = event.ok_or_else(|| {
            DomainError::Conflict(format!("shipment {shipment_id} dispatch was a no-op"))
        })?;
        self.push_event(event);
        self.push_ledger(
            at,
            LedgerKind::ShipmentDispatched,
            LedgerSubject {
                order_id: &shipment.po_id,
                entity_id: shipment_id,
                description: format!("Shipment {shipment_id} dispatched"),
            },
            value.minor_units,
            &order.currency,
            idempotency_key,
        );
        if order.state() == ORDER_IN_PRODUCTION {
            let mut order = order;
            let po_cmd = TransitionCmd::new(format!("{idempotency_key}:po"), actor.clone(), at);
            let po_event = transition(
                &mut order,
                &po_cmd,
                ORDER_SHIPPED,
                &[(ORDER_IN_PRODUCTION, ORDER_SHIPPED)],
                |_| Ok(()),
            )?;
            if let Some(po_event) = po_event {
                self.push_event(po_event);
            }
            self.orders.insert(shipment.po_id.clone(), order);
        }
        self.shipments
            .insert(shipment_id.to_string(), shipment.clone());
        self.record_key(idempotency_key, shipment_id);
        Ok(shipment)
    }

    pub fn confirm_delivery(
        &mut self,
        delivery_id: &str,
        shipment_id: &str,
        lines: &[(String, i64)],
        idempotency_key: &str,
        at: &str,
    ) -> Result<Delivery, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, delivery_id)? {
            return self
                .deliveries
                .get(delivery_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("delivery {delivery_id}")));
        }
        let shipment = self
            .shipment(shipment_id)
            .ok_or_else(|| DomainError::NotFound(format!("shipment {shipment_id}")))?
            .clone();
        if shipment.status != SHIPMENT_DISPATCHED {
            return Err(DomainError::InvalidTransition {
                entity: "shipment".to_string(),
                from: shipment.status.clone(),
                to: SHIPMENT_DELIVERED.to_string(),
                reason: "only dispatched shipments can be delivered".to_string(),
            });
        }
        if lines.is_empty() {
            return Err(DomainError::Validation(
                "delivery must contain at least one line".to_string(),
            ));
        }
        let shipment_map: HashMap<&str, &ShipmentLine> = shipment
            .lines
            .iter()
            .map(|line| (line.order_line_id.as_str(), line))
            .collect();
        let mut seen = HashSet::new();
        let mut delivery_lines = Vec::with_capacity(lines.len());
        for (line_id, quantity) in lines {
            if !seen.insert(line_id.as_str()) {
                return Err(DomainError::Validation(format!(
                    "duplicate line {line_id} in delivery"
                )));
            }
            let shipment_line = shipment_map
                .get(line_id.as_str())
                .ok_or_else(|| DomainError::NotFound(format!("shipment line {line_id}")))?;
            if *quantity != shipment_line.quantity {
                return Err(DomainError::Validation(format!(
                    "delivery quantity for line {line_id} must equal shipped quantity {}",
                    shipment_line.quantity
                )));
            }
            delivery_lines.push(ShipmentLine {
                order_line_id: line_id.clone(),
                quantity: *quantity,
                unit_price_minor: shipment_line.unit_price_minor,
            });
        }
        if delivery_lines.len() != shipment.lines.len() {
            return Err(DomainError::Validation(
                "delivery must cover every shipment line".to_string(),
            ));
        }
        let delivery = Delivery {
            id: delivery_id.to_string(),
            shipment_id: shipment_id.to_string(),
            po_id: shipment.po_id.clone(),
            lines: delivery_lines,
            delivered_at: at.to_string(),
        };
        let mut shipment = shipment;
        let cmd = TransitionCmd::new(
            format!("{idempotency_key}:shipment"),
            Actor::human("system", Role::Operations),
            at,
        );
        let event = transition(
            &mut shipment,
            &cmd,
            SHIPMENT_DELIVERED,
            &[(SHIPMENT_DISPATCHED, SHIPMENT_DELIVERED)],
            |_| Ok(()),
        )?;
        let event = event.ok_or_else(|| {
            DomainError::Conflict(format!("shipment {shipment_id} delivery was a no-op"))
        })?;
        self.push_event(event);
        let currency = self
            .order(&shipment.po_id)
            .ok_or_else(|| DomainError::NotFound(format!("order {}", shipment.po_id)))?
            .currency
            .clone();
        let value = shipment.value_in(&currency)?;
        self.push_ledger(
            at,
            LedgerKind::DeliveryReceived,
            LedgerSubject {
                order_id: &shipment.po_id,
                entity_id: delivery_id,
                description: format!("Delivery {delivery_id} received"),
            },
            value.minor_units,
            &currency,
            idempotency_key,
        );
        let po_id = shipment.po_id.clone();
        let all_delivered = self
            .shipments_for(&po_id)
            .iter()
            .all(|item| item.id == shipment_id || item.status == SHIPMENT_DELIVERED);
        if all_delivered {
            let mut order = self
                .order(&po_id)
                .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")))?
                .clone();
            if order.state() == ORDER_SHIPPED {
                let po_cmd = TransitionCmd::new(
                    format!("{idempotency_key}:po"),
                    Actor::human("system", Role::Operations),
                    at,
                );
                let po_event = transition(
                    &mut order,
                    &po_cmd,
                    ORDER_DELIVERED,
                    &[(ORDER_SHIPPED, ORDER_DELIVERED)],
                    |_| Ok(()),
                )?;
                if let Some(po_event) = po_event {
                    self.push_event(po_event);
                }
                self.orders.insert(po_id.clone(), order);
            }
        }
        self.deliveries
            .insert(delivery_id.to_string(), delivery.clone());
        self.shipments.insert(shipment_id.to_string(), shipment);
        self.record_key(idempotency_key, delivery_id);
        Ok(delivery)
    }

    pub fn request_return(
        &mut self,
        po_id: &str,
        lines: &[(String, i64)],
        reason: &str,
        return_id: &str,
        idempotency_key: &str,
        at: &str,
    ) -> Result<ReturnRequest, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, return_id)? {
            return self
                .return_request(return_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("return {return_id}")));
        }
        let order = self
            .order(po_id)
            .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")))?
            .clone();
        if order.state() != ORDER_DELIVERED && order.state() != ORDER_RETURNED {
            return Err(DomainError::InvalidTransition {
                entity: "purchase_order".to_string(),
                from: order.state().to_string(),
                to: RETURN_REQUESTED.to_string(),
                reason: "returns require a delivered order".to_string(),
            });
        }
        if lines.is_empty() {
            return Err(DomainError::Validation(
                "return must contain at least one line".to_string(),
            ));
        }
        let received: HashMap<&str, i64> = self
            .deliveries_for(po_id)
            .iter()
            .flat_map(|delivery| delivery.lines.iter())
            .fold(HashMap::new(), |mut map, line| {
                *map.entry(line.order_line_id.as_str()).or_insert(0) += line.quantity;
                map
            });
        let mut already_returned: HashMap<&str, i64> = HashMap::new();
        for returned in self.returns_for(po_id) {
            if returned.status == RETURN_REJECTED {
                continue;
            }
            for line in &returned.lines {
                *already_returned
                    .entry(line.order_line_id.as_str())
                    .or_insert(0) += line.quantity;
            }
        }
        let mut seen = HashSet::new();
        let mut return_lines = Vec::with_capacity(lines.len());
        for (line_id, quantity) in lines {
            if !seen.insert(line_id.as_str()) {
                return Err(DomainError::Validation(format!(
                    "duplicate line {line_id} in return"
                )));
            }
            if *quantity <= 0 {
                return Err(DomainError::Validation(format!(
                    "return quantity for line {line_id} must be positive"
                )));
            }
            let order_line = order
                .line(line_id)
                .ok_or_else(|| DomainError::NotFound(format!("order line {line_id}")))?;
            let received_qty = received.get(line_id.as_str()).copied().unwrap_or(0);
            let prior = already_returned.get(line_id.as_str()).copied().unwrap_or(0);
            let remaining = received_qty
                .checked_sub(prior)
                .ok_or_else(|| DomainError::Validation("return quantity underflow".to_string()))?;
            if *quantity > remaining {
                return Err(DomainError::Conflict(format!(
                    "over-return for line {line_id}: requested {quantity} > remaining {remaining}"
                )));
            }
            quantity
                .checked_mul(order_line.unit_price_minor)
                .ok_or_else(|| DomainError::Validation("return value overflow".to_string()))?;
            return_lines.push(ReturnLine::new(
                line_id.clone(),
                *quantity,
                order_line.unit_price_minor,
            ));
        }
        let returned = ReturnRequest {
            id: return_id.to_string(),
            po_id: po_id.to_string(),
            lines: return_lines,
            reason: {
                require_non_empty(reason, "return reason")?;
                reason.to_string()
            },
            status: RETURN_REQUESTED.to_string(),
            approval_id: None,
            refund_minor: None,
            created_at: at.to_string(),
            decided_at: None,
            history: Vec::new(),
        };
        self.returns.insert(return_id.to_string(), returned.clone());
        self.record_key(idempotency_key, return_id);
        Ok(returned)
    }

    pub fn approve_return(
        &mut self,
        return_id: &str,
        approval_id: &str,
        actor: &Actor,
        idempotency_key: &str,
        at: &str,
    ) -> Result<ReturnRequest, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, return_id)? {
            return self
                .return_request(return_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("return {return_id}")));
        }
        let mut returned = self
            .return_request(return_id)
            .ok_or_else(|| DomainError::NotFound(format!("return {return_id}")))?
            .clone();
        if returned.status != RETURN_REQUESTED {
            return Err(DomainError::InvalidTransition {
                entity: "return_request".to_string(),
                from: returned.status.clone(),
                to: RETURN_APPROVED.to_string(),
                reason: "only requested returns can be approved".to_string(),
            });
        }
        let order = self
            .order(&returned.po_id)
            .ok_or_else(|| DomainError::NotFound(format!("order {}", returned.po_id)))?
            .clone();
        let value = returned.minor_units()?;
        let revision = order.revision();
        let cmd = TransitionCmd::new(idempotency_key, actor.clone(), at);
        let event = transition(
            &mut returned,
            &cmd,
            RETURN_APPROVED,
            &[(RETURN_REQUESTED, RETURN_APPROVED)],
            |returned| {
                self.approvals.require(
                    Some(approval_id),
                    crate::common::Action::AcceptVariance,
                    &returned.po_id,
                    revision,
                    Some(Money {
                        minor_units: value,
                        currency: order.currency.clone(),
                    }),
                    at,
                )?;
                if returned.status != RETURN_REQUESTED {
                    return Err(DomainError::InvalidTransition {
                        entity: "return_request".to_string(),
                        from: returned.status.to_string(),
                        to: RETURN_APPROVED.to_string(),
                        reason: "return is not requested".to_string(),
                    });
                }
                Ok(())
            },
        )?;
        let event = event.ok_or_else(|| {
            DomainError::Conflict(format!("return {return_id} approval was a no-op"))
        })?;
        self.push_event(event);
        self.push_ledger(
            at,
            LedgerKind::ReturnApproved,
            LedgerSubject {
                order_id: &returned.po_id,
                entity_id: return_id,
                description: format!("Return {return_id} approved"),
            },
            value,
            &order.currency,
            idempotency_key,
        );
        if order.state() == ORDER_DELIVERED {
            let mut order = order;
            let po_cmd = TransitionCmd::new(format!("{idempotency_key}:po"), actor.clone(), at);
            let po_event = transition(
                &mut order,
                &po_cmd,
                ORDER_RETURNED,
                &[(ORDER_DELIVERED, ORDER_RETURNED)],
                |_| Ok(()),
            )?;
            if let Some(po_event) = po_event {
                self.push_event(po_event);
            }
            self.orders.insert(returned.po_id.clone(), order);
        }
        self.returns.insert(return_id.to_string(), returned.clone());
        self.record_key(idempotency_key, return_id);
        Ok(returned)
    }

    pub fn refund_return(
        &mut self,
        return_id: &str,
        actor: &Actor,
        idempotency_key: &str,
        at: &str,
    ) -> Result<ReturnRequest, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, return_id)? {
            return self
                .return_request(return_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("return {return_id}")));
        }
        let mut returned = self
            .return_request(return_id)
            .ok_or_else(|| DomainError::NotFound(format!("return {return_id}")))?
            .clone();
        if returned.status == RETURN_REFUNDED {
            return Err(DomainError::Conflict(format!(
                "return {return_id} is already refunded"
            )));
        }
        if returned.status != RETURN_APPROVED {
            return Err(DomainError::InvalidTransition {
                entity: "return_request".to_string(),
                from: returned.status.clone(),
                to: RETURN_REFUNDED.to_string(),
                reason: "only approved returns can be refunded".to_string(),
            });
        }
        let order = self
            .order(&returned.po_id)
            .ok_or_else(|| DomainError::NotFound(format!("order {}", returned.po_id)))?
            .clone();
        let refund = returned.minor_units()?;
        returned.refund_minor = Some(refund);
        let cmd = TransitionCmd::new(idempotency_key, actor.clone(), at);
        let event = transition(
            &mut returned,
            &cmd,
            RETURN_REFUNDED,
            &[(RETURN_APPROVED, RETURN_REFUNDED)],
            |returned| {
                if returned.status != RETURN_APPROVED {
                    return Err(DomainError::InvalidTransition {
                        entity: "return_request".to_string(),
                        from: returned.status.to_string(),
                        to: RETURN_REFUNDED.to_string(),
                        reason: "return is not approved".to_string(),
                    });
                }
                Ok(())
            },
        )?;
        let event = event.ok_or_else(|| {
            DomainError::Conflict(format!("return {return_id} refund was a no-op"))
        })?;
        self.push_event(event);
        self.push_ledger(
            at,
            LedgerKind::RefundIssued,
            LedgerSubject {
                order_id: &returned.po_id,
                entity_id: return_id,
                description: format!("Refund for return {return_id}"),
            },
            refund,
            &order.currency,
            idempotency_key,
        );
        self.returns.insert(return_id.to_string(), returned.clone());
        self.record_key(idempotency_key, return_id);
        Ok(returned)
    }

    pub fn reject_return(
        &mut self,
        return_id: &str,
        actor: &Actor,
        idempotency_key: &str,
        at: &str,
    ) -> Result<ReturnRequest, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, return_id)? {
            return self
                .return_request(return_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("return {return_id}")));
        }
        let mut returned = self
            .return_request(return_id)
            .ok_or_else(|| DomainError::NotFound(format!("return {return_id}")))?
            .clone();
        if returned.status != RETURN_REQUESTED {
            return Err(DomainError::InvalidTransition {
                entity: "return_request".to_string(),
                from: returned.status.clone(),
                to: RETURN_REJECTED.to_string(),
                reason: "only requested returns can be rejected".to_string(),
            });
        }
        let cmd = TransitionCmd::new(idempotency_key, actor.clone(), at);
        let event = transition(
            &mut returned,
            &cmd,
            RETURN_REJECTED,
            &[(RETURN_REQUESTED, RETURN_REJECTED)],
            |_| Ok(()),
        )?;
        let event = event.ok_or_else(|| {
            DomainError::Conflict(format!("return {return_id} rejection was a no-op"))
        })?;
        self.push_event(event);
        self.returns.insert(return_id.to_string(), returned.clone());
        self.record_key(idempotency_key, return_id);
        Ok(returned)
    }

    pub fn close_order(
        &mut self,
        po_id: &str,
        actor: &Actor,
        idempotency_key: &str,
        at: &str,
    ) -> Result<PurchaseOrder, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, po_id)? {
            return self
                .order(po_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")));
        }
        let mut order = self
            .order(po_id)
            .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")))?
            .clone();
        if order.state() != ORDER_DELIVERED && order.state() != ORDER_RETURNED {
            return Err(DomainError::InvalidTransition {
                entity: "purchase_order".to_string(),
                from: order.state().to_string(),
                to: ORDER_CLOSED.to_string(),
                reason: "only delivered or returned orders can be closed".to_string(),
            });
        }
        if self.returns_for(po_id).iter().any(|returned| {
            returned.status == RETURN_REQUESTED || returned.status == RETURN_APPROVED
        }) {
            return Err(DomainError::GuardFailed(format!(
                "order {po_id} has a non-terminal return"
            )));
        }
        reconcile(self, po_id)?;
        let cmd = TransitionCmd::new(idempotency_key, actor.clone(), at);
        let event = transition(
            &mut order,
            &cmd,
            ORDER_CLOSED,
            &[
                (ORDER_DELIVERED, ORDER_CLOSED),
                (ORDER_RETURNED, ORDER_CLOSED),
            ],
            |current| {
                if current.state() != ORDER_DELIVERED && current.state() != ORDER_RETURNED {
                    return Err(DomainError::InvalidTransition {
                        entity: "purchase_order".to_string(),
                        from: current.state().to_string(),
                        to: ORDER_CLOSED.to_string(),
                        reason: "order is not deliverable".to_string(),
                    });
                }
                Ok(())
            },
        )?;
        let event = event
            .ok_or_else(|| DomainError::Conflict(format!("order {po_id} closure was a no-op")))?;
        self.push_event(event);
        self.orders.insert(po_id.to_string(), order.clone());
        self.record_key(idempotency_key, po_id);
        Ok(order)
    }

    pub fn cancel_order(
        &mut self,
        po_id: &str,
        actor: &Actor,
        idempotency_key: &str,
        at: &str,
    ) -> Result<PurchaseOrder, DomainError> {
        parse_instant(at)?;
        if let Some(()) = self.check_idempotency(idempotency_key, po_id)? {
            return self
                .order(po_id)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")));
        }
        let mut order = self
            .order(po_id)
            .ok_or_else(|| DomainError::NotFound(format!("order {po_id}")))?
            .clone();
        let cmd = TransitionCmd::new(idempotency_key, actor.clone(), at);
        let event = transition(
            &mut order,
            &cmd,
            ORDER_CANCELLED,
            &[
                (ORDER_DRAFT, ORDER_CANCELLED),
                (ORDER_SENT, ORDER_CANCELLED),
                (ORDER_SAMPLE_REQUESTED, ORDER_CANCELLED),
                (ORDER_SAMPLE_APPROVED, ORDER_CANCELLED),
                (ORDER_IN_PRODUCTION, ORDER_CANCELLED),
                (ORDER_SHIPPED, ORDER_CANCELLED),
                (ORDER_DELIVERED, ORDER_CANCELLED),
            ],
            |current| {
                if is_terminal_order(current.state()) {
                    return Err(DomainError::InvalidTransition {
                        entity: "purchase_order".to_string(),
                        from: current.state().to_string(),
                        to: ORDER_CANCELLED.to_string(),
                        reason: "terminal orders cannot be cancelled".to_string(),
                    });
                }
                Ok(())
            },
        )?;
        let event = event.ok_or_else(|| {
            DomainError::Conflict(format!("order {po_id} cancellation was a no-op"))
        })?;
        self.push_event(event);
        self.orders.insert(po_id.to_string(), order.clone());
        self.record_key(idempotency_key, po_id);
        Ok(order)
    }
}

// ---------------------------------------------------------------- scenario/simulator

#[derive(Clone, Debug)]
pub struct ScenarioStep {
    pub at: String,
    pub action: ScenarioAction,
}

#[derive(Clone, Debug)]
pub enum ScenarioAction {
    CreateOrder {
        spec: NewOrder,
        idempotency_key: String,
    },
    RequestApproval {
        approval_id: String,
        action: Action,
        entity_type: String,
        entity_id: String,
        revision: u32,
        amount_minor: i64,
        currency: String,
        approver_id: String,
        expires_at: String,
    },
    DecideApproval {
        approval_id: String,
        approver_id: String,
        approved: bool,
        note: Option<String>,
    },
    SendPo {
        po_id: String,
        approval_id: String,
        idempotency_key: String,
    },
    RequestSample {
        sample_id: String,
        po_id: String,
        line_id: String,
        quantity: i64,
        idempotency_key: String,
    },
    ApproveSample {
        sample_id: String,
        approver_id: String,
        idempotency_key: String,
    },
    StartProduction {
        po_id: String,
        approval_id: String,
        idempotency_key: String,
    },
    CompleteProduction {
        po_id: String,
        idempotency_key: String,
    },
    CreateShipment {
        shipment_id: String,
        po_id: String,
        lines: Vec<(String, i64)>,
        idempotency_key: String,
    },
    DispatchShipment {
        shipment_id: String,
        approval_id: String,
        idempotency_key: String,
    },
    ConfirmDelivery {
        delivery_id: String,
        shipment_id: String,
        lines: Vec<(String, i64)>,
        idempotency_key: String,
    },
    RequestReturn {
        return_id: String,
        po_id: String,
        lines: Vec<(String, i64)>,
        reason: String,
        idempotency_key: String,
    },
    ApproveReturn {
        return_id: String,
        approval_id: String,
        idempotency_key: String,
    },
    RefundReturn {
        return_id: String,
        idempotency_key: String,
    },
    RejectReturn {
        return_id: String,
        idempotency_key: String,
    },
    CloseOrder {
        po_id: String,
        idempotency_key: String,
    },
    CancelOrder {
        po_id: String,
        idempotency_key: String,
    },
}

#[derive(Clone, Debug)]
pub struct Scenario {
    pub buyer: Actor,
    pub approver: Actor,
    pub warehouse: Actor,
    pub steps: Vec<ScenarioStep>,
}

impl Scenario {
    /// Deterministic happy path: create/send PO, samples, production, a full
    /// shipment and delivery, one returned unit, refund, then close.
    pub fn happy_path() -> Self {
        let buyer = Actor::human("buyer-1", Role::Buyer);
        let approver = Actor::human("manager-1", Role::ProcurementManager);
        let warehouse = Actor::human("warehouse-1", Role::Operations);
        let spec = NewOrder {
            id: "po-happy".to_string(),
            supplier_id: "supplier-1".to_string(),
            buyer_id: "buyer-1".to_string(),
            currency: "USD".to_string(),
            lines: vec![
                OrderLine::new("l1", "SKU-1", 10, 1000),
                OrderLine::new("l2", "SKU-2", 5, 2000),
            ],
            freight_minor: 500,
            tax_minor: 300,
            discount_minor: 0,
        };
        let step = |at: &str, action: ScenarioAction| ScenarioStep {
            at: at.to_string(),
            action,
        };
        let steps = vec![
            step(
                "2026-01-05T09:00:00Z",
                ScenarioAction::CreateOrder {
                    spec,
                    idempotency_key: "create-po".to_string(),
                },
            ),
            step(
                "2026-01-05T09:01:00Z",
                ScenarioAction::RequestApproval {
                    approval_id: "ap-po".to_string(),
                    action: Action::PoSubmission,
                    entity_type: "purchase_order".to_string(),
                    entity_id: "po-happy".to_string(),
                    revision: 0,
                    amount_minor: 20_800,
                    currency: "USD".to_string(),
                    approver_id: "manager-1".to_string(),
                    expires_at: "2026-01-12T09:01:00Z".to_string(),
                },
            ),
            step(
                "2026-01-05T09:02:00Z",
                ScenarioAction::DecideApproval {
                    approval_id: "ap-po".to_string(),
                    approver_id: "manager-1".to_string(),
                    approved: true,
                    note: Some("approved".to_string()),
                },
            ),
            step(
                "2026-01-05T09:03:00Z",
                ScenarioAction::SendPo {
                    po_id: "po-happy".to_string(),
                    approval_id: "ap-po".to_string(),
                    idempotency_key: "send-po".to_string(),
                },
            ),
            step(
                "2026-01-06T09:00:00Z",
                ScenarioAction::RequestSample {
                    sample_id: "sample-l1".to_string(),
                    po_id: "po-happy".to_string(),
                    line_id: "l1".to_string(),
                    quantity: 2,
                    idempotency_key: "sample-l1-key".to_string(),
                },
            ),
            step(
                "2026-01-06T09:01:00Z",
                ScenarioAction::RequestSample {
                    sample_id: "sample-l2".to_string(),
                    po_id: "po-happy".to_string(),
                    line_id: "l2".to_string(),
                    quantity: 1,
                    idempotency_key: "sample-l2-key".to_string(),
                },
            ),
            step(
                "2026-01-07T09:00:00Z",
                ScenarioAction::ApproveSample {
                    sample_id: "sample-l1".to_string(),
                    approver_id: "manager-1".to_string(),
                    idempotency_key: "sample-l1-ok".to_string(),
                },
            ),
            step(
                "2026-01-07T09:01:00Z",
                ScenarioAction::ApproveSample {
                    sample_id: "sample-l2".to_string(),
                    approver_id: "manager-1".to_string(),
                    idempotency_key: "sample-l2-ok".to_string(),
                },
            ),
            step(
                "2026-01-07T09:02:00Z",
                ScenarioAction::RequestApproval {
                    approval_id: "ap-prod".to_string(),
                    action: Action::ProductionRelease,
                    entity_type: "purchase_order".to_string(),
                    entity_id: "po-happy".to_string(),
                    revision: 3,
                    amount_minor: 20_800,
                    currency: "USD".to_string(),
                    approver_id: "manager-1".to_string(),
                    expires_at: "2026-01-14T09:02:00Z".to_string(),
                },
            ),
            step(
                "2026-01-07T09:03:00Z",
                ScenarioAction::DecideApproval {
                    approval_id: "ap-prod".to_string(),
                    approver_id: "manager-1".to_string(),
                    approved: true,
                    note: None,
                },
            ),
            step(
                "2026-01-07T09:04:00Z",
                ScenarioAction::StartProduction {
                    po_id: "po-happy".to_string(),
                    approval_id: "ap-prod".to_string(),
                    idempotency_key: "start-production".to_string(),
                },
            ),
            step(
                "2026-01-08T09:00:00Z",
                ScenarioAction::CompleteProduction {
                    po_id: "po-happy".to_string(),
                    idempotency_key: "complete-production".to_string(),
                },
            ),
            step(
                "2026-01-09T09:00:00Z",
                ScenarioAction::CreateShipment {
                    shipment_id: "ship-1".to_string(),
                    po_id: "po-happy".to_string(),
                    lines: vec![("l1".to_string(), 10), ("l2".to_string(), 5)],
                    idempotency_key: "create-shipment".to_string(),
                },
            ),
            step(
                "2026-01-09T09:01:00Z",
                ScenarioAction::RequestApproval {
                    approval_id: "ap-ship".to_string(),
                    action: Action::ShipmentDispatch,
                    entity_type: "purchase_order".to_string(),
                    entity_id: "po-happy".to_string(),
                    revision: 4,
                    amount_minor: 20_000,
                    currency: "USD".to_string(),
                    approver_id: "manager-1".to_string(),
                    expires_at: "2026-01-16T09:01:00Z".to_string(),
                },
            ),
            step(
                "2026-01-09T09:02:00Z",
                ScenarioAction::DecideApproval {
                    approval_id: "ap-ship".to_string(),
                    approver_id: "manager-1".to_string(),
                    approved: true,
                    note: None,
                },
            ),
            step(
                "2026-01-09T09:03:00Z",
                ScenarioAction::DispatchShipment {
                    shipment_id: "ship-1".to_string(),
                    approval_id: "ap-ship".to_string(),
                    idempotency_key: "dispatch-shipment".to_string(),
                },
            ),
            step(
                "2026-01-10T09:00:00Z",
                ScenarioAction::ConfirmDelivery {
                    delivery_id: "delivery-1".to_string(),
                    shipment_id: "ship-1".to_string(),
                    lines: vec![("l1".to_string(), 10), ("l2".to_string(), 5)],
                    idempotency_key: "deliver-shipment".to_string(),
                },
            ),
            step(
                "2026-01-11T09:00:00Z",
                ScenarioAction::RequestReturn {
                    return_id: "return-1".to_string(),
                    po_id: "po-happy".to_string(),
                    lines: vec![("l1".to_string(), 1)],
                    reason: "damaged in transit".to_string(),
                    idempotency_key: "request-return".to_string(),
                },
            ),
            step(
                "2026-01-11T09:01:00Z",
                ScenarioAction::RequestApproval {
                    approval_id: "ap-return".to_string(),
                    action: Action::AcceptVariance,
                    entity_type: "purchase_order".to_string(),
                    entity_id: "po-happy".to_string(),
                    revision: 6,
                    amount_minor: 1_000,
                    currency: "USD".to_string(),
                    approver_id: "manager-1".to_string(),
                    expires_at: "2026-01-18T09:01:00Z".to_string(),
                },
            ),
            step(
                "2026-01-11T09:02:00Z",
                ScenarioAction::DecideApproval {
                    approval_id: "ap-return".to_string(),
                    approver_id: "manager-1".to_string(),
                    approved: true,
                    note: None,
                },
            ),
            step(
                "2026-01-11T09:03:00Z",
                ScenarioAction::ApproveReturn {
                    return_id: "return-1".to_string(),
                    approval_id: "ap-return".to_string(),
                    idempotency_key: "approve-return".to_string(),
                },
            ),
            step(
                "2026-01-11T09:04:00Z",
                ScenarioAction::RefundReturn {
                    return_id: "return-1".to_string(),
                    idempotency_key: "refund-return".to_string(),
                },
            ),
            step(
                "2026-01-12T09:00:00Z",
                ScenarioAction::CloseOrder {
                    po_id: "po-happy".to_string(),
                    idempotency_key: "close-order".to_string(),
                },
            ),
        ];
        Self {
            buyer,
            approver,
            warehouse,
            steps,
        }
    }
}

#[derive(Debug)]
pub struct SimulationOutcome {
    pub success: bool,
    pub completed_steps: usize,
    pub total_steps: usize,
    pub events: Vec<DomainEvent>,
    pub ledger: Vec<LedgerEntry>,
    pub final_states: BTreeMap<String, String>,
    pub orders: Vec<PurchaseOrder>,
    pub shipments: Vec<Shipment>,
    pub returns: Vec<ReturnRequest>,
    pub reconciliation: Option<Reconciliation>,
    pub error: Option<DomainError>,
}

fn final_states(engine: &FulfillmentEngine) -> BTreeMap<String, String> {
    let mut states = BTreeMap::new();
    for order in engine.orders() {
        states.insert(format!("order:{}", order.id), order.state.clone());
    }
    for shipment in engine.shipments() {
        states.insert(format!("shipment:{}", shipment.id), shipment.status.clone());
    }
    for returned in engine.returns() {
        states.insert(format!("return:{}", returned.id), returned.status.clone());
    }
    states
}

fn make_outcome(
    success: bool,
    completed_steps: usize,
    total_steps: usize,
    engine: &FulfillmentEngine,
    error: Option<DomainError>,
) -> SimulationOutcome {
    let reconciliation = engine
        .orders()
        .first()
        .and_then(|order| reconcile(engine, &order.id).ok());
    SimulationOutcome {
        success,
        completed_steps,
        total_steps,
        events: engine.events().to_vec(),
        ledger: engine.ledger().to_vec(),
        final_states: final_states(engine),
        orders: engine.orders().into_iter().cloned().collect(),
        shipments: engine.shipments().into_iter().cloned().collect(),
        returns: engine.returns().into_iter().cloned().collect(),
        reconciliation,
        error,
    }
}

fn execute_step(
    engine: &mut FulfillmentEngine,
    scenario: &Scenario,
    step: &ScenarioStep,
) -> Result<(), DomainError> {
    match &step.action {
        ScenarioAction::CreateOrder {
            spec,
            idempotency_key,
        } => {
            engine.create_order(spec.clone(), &step.at, idempotency_key)?;
        }
        ScenarioAction::RequestApproval {
            approval_id,
            action,
            entity_type,
            entity_id,
            revision,
            amount_minor,
            currency,
            approver_id,
            expires_at,
        } => {
            let request = NewApproval {
                id: approval_id.clone(),
                action: *action,
                entity_type: entity_type.clone(),
                entity_id: entity_id.clone(),
                revision: *revision,
                amount: Some(Money::new(*amount_minor, currency)?),
                requester: scenario.buyer.clone(),
                approver: Actor::human(approver_id.clone(), Role::Approver),
                rationale: "scenario approval".to_string(),
                evidence_refs: Vec::new(),
                created_at: step.at.clone(),
                expires_at: expires_at.clone(),
            };
            engine.request_approval(request)?;
        }
        ScenarioAction::DecideApproval {
            approval_id,
            approver_id,
            approved,
            note,
        } => {
            engine.decide_approval(
                approval_id,
                approver_id,
                *approved,
                note.as_deref(),
                &step.at,
            )?;
        }
        ScenarioAction::SendPo {
            po_id,
            approval_id,
            idempotency_key,
        } => {
            engine.send_po(
                po_id,
                approval_id,
                &scenario.buyer,
                idempotency_key,
                &step.at,
            )?;
        }
        ScenarioAction::RequestSample {
            sample_id,
            po_id,
            line_id,
            quantity,
            idempotency_key,
        } => {
            engine.request_sample(
                po_id,
                line_id,
                *quantity,
                sample_id,
                idempotency_key,
                &step.at,
            )?;
        }
        ScenarioAction::ApproveSample {
            sample_id,
            approver_id,
            idempotency_key,
        } => {
            let approver = Actor::human(approver_id.clone(), Role::QA);
            engine.approve_sample(sample_id, &approver, idempotency_key, &step.at)?;
        }
        ScenarioAction::StartProduction {
            po_id,
            approval_id,
            idempotency_key,
        } => {
            engine.start_production(
                po_id,
                approval_id,
                &scenario.warehouse,
                idempotency_key,
                &step.at,
            )?;
        }
        ScenarioAction::CompleteProduction {
            po_id,
            idempotency_key,
        } => {
            engine.complete_production(po_id, idempotency_key, &step.at)?;
        }
        ScenarioAction::CreateShipment {
            shipment_id,
            po_id,
            lines,
            idempotency_key,
        } => {
            engine.create_shipment(po_id, lines, shipment_id, idempotency_key, &step.at)?;
        }
        ScenarioAction::DispatchShipment {
            shipment_id,
            approval_id,
            idempotency_key,
        } => {
            engine.dispatch_shipment(
                shipment_id,
                approval_id,
                &scenario.warehouse,
                idempotency_key,
                &step.at,
            )?;
        }
        ScenarioAction::ConfirmDelivery {
            delivery_id,
            shipment_id,
            lines,
            idempotency_key,
        } => {
            engine.confirm_delivery(delivery_id, shipment_id, lines, idempotency_key, &step.at)?;
        }
        ScenarioAction::RequestReturn {
            return_id,
            po_id,
            lines,
            reason,
            idempotency_key,
        } => {
            engine.request_return(po_id, lines, reason, return_id, idempotency_key, &step.at)?;
        }
        ScenarioAction::ApproveReturn {
            return_id,
            approval_id,
            idempotency_key,
        } => {
            engine.approve_return(
                return_id,
                approval_id,
                &scenario.approver,
                idempotency_key,
                &step.at,
            )?;
        }
        ScenarioAction::RefundReturn {
            return_id,
            idempotency_key,
        } => {
            engine.refund_return(return_id, &scenario.buyer, idempotency_key, &step.at)?;
        }
        ScenarioAction::RejectReturn {
            return_id,
            idempotency_key,
        } => {
            engine.reject_return(return_id, &scenario.buyer, idempotency_key, &step.at)?;
        }
        ScenarioAction::CloseOrder {
            po_id,
            idempotency_key,
        } => {
            engine.close_order(po_id, &scenario.buyer, idempotency_key, &step.at)?;
        }
        ScenarioAction::CancelOrder {
            po_id,
            idempotency_key,
        } => {
            engine.cancel_order(po_id, &scenario.buyer, idempotency_key, &step.at)?;
        }
    }
    Ok(())
}

/// Run a scenario to completion (or until the first failing step). The outcome
/// is deterministic: same steps/timestamps produce the same events, ledger and
/// final states.
pub fn run_scenario(scenario: &Scenario) -> SimulationOutcome {
    let mut engine = FulfillmentEngine::new();
    let mut completed_steps = 0_usize;
    for (index, step) in scenario.steps.iter().enumerate() {
        match execute_step(&mut engine, scenario, step) {
            Ok(()) => completed_steps = index + 1,
            Err(error) => {
                return make_outcome(
                    false,
                    completed_steps,
                    scenario.steps.len(),
                    &engine,
                    Some(error),
                )
            }
        }
    }
    make_outcome(true, completed_steps, scenario.steps.len(), &engine, None)
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn line(id: &str, sku: &str, quantity: i64, unit_price_minor: i64) -> OrderLine {
        OrderLine::new(id, sku, quantity, unit_price_minor)
    }

    fn spec() -> NewOrder {
        NewOrder {
            id: "po-1".to_string(),
            supplier_id: "supplier-1".to_string(),
            buyer_id: "buyer-1".to_string(),
            currency: "USD".to_string(),
            lines: vec![line("l1", "SKU-1", 10, 1000), line("l2", "SKU-2", 5, 2000)],
            freight_minor: 500,
            tax_minor: 300,
            discount_minor: 0,
        }
    }

    fn buyer() -> Actor {
        Actor::human("buyer-1", Role::Buyer)
    }

    fn approver() -> Actor {
        Actor::human("manager-1", Role::ProcurementManager)
    }

    fn qa() -> Actor {
        Actor::human("qa-1", Role::QA)
    }

    fn warehouse() -> Actor {
        Actor::human("warehouse-1", Role::Operations)
    }

    fn request_approval(
        engine: &mut FulfillmentEngine,
        id: &str,
        action: Action,
        po_id: &str,
        revision: u32,
        amount_minor: i64,
        at: &str,
    ) -> Approval {
        engine
            .request_approval(NewApproval {
                id: id.to_string(),
                action,
                entity_type: "purchase_order".to_string(),
                entity_id: po_id.to_string(),
                revision,
                amount: Some(Money::usd(amount_minor)),
                requester: buyer(),
                approver: approver(),
                rationale: "test approval".to_string(),
                evidence_refs: Vec::new(),
                created_at: at.to_string(),
                expires_at: "2026-12-31T00:00:00Z".to_string(),
            })
            .unwrap()
    }

    fn approve(engine: &mut FulfillmentEngine, id: &str, at: &str) -> Approval {
        engine
            .decide_approval(id, "manager-1", true, Some("approved"), at)
            .unwrap()
    }

    fn deny(engine: &mut FulfillmentEngine, id: &str, at: &str) {
        engine
            .decide_approval(id, "manager-1", false, Some("denied"), at)
            .unwrap();
    }

    fn create_sent(engine: &mut FulfillmentEngine) {
        engine
            .create_order(spec(), "2026-01-05T09:00:00Z", "create-1")
            .unwrap();
        let total = engine.order("po-1").unwrap().totals().unwrap().minor_units;
        request_approval(
            engine,
            "ap-po",
            Action::PoSubmission,
            "po-1",
            0,
            total,
            "2026-01-05T09:01:00Z",
        );
        approve(engine, "ap-po", "2026-01-05T09:02:00Z");
        engine
            .send_po("po-1", "ap-po", &buyer(), "send-1", "2026-01-05T09:03:00Z")
            .unwrap();
    }

    fn samples_and_production(engine: &mut FulfillmentEngine) {
        engine
            .request_sample("po-1", "l1", 2, "s1", "sample-1", "2026-01-06T09:00:00Z")
            .unwrap();
        engine
            .request_sample("po-1", "l2", 1, "s2", "sample-2", "2026-01-06T09:01:00Z")
            .unwrap();
        engine
            .approve_sample("s1", &qa(), "sample-ok-1", "2026-01-07T09:00:00Z")
            .unwrap();
        engine
            .approve_sample("s2", &qa(), "sample-ok-2", "2026-01-07T09:01:00Z")
            .unwrap();
        let revision = engine.order("po-1").unwrap().revision();
        let total = engine.order("po-1").unwrap().totals().unwrap().minor_units;
        request_approval(
            engine,
            "ap-prod",
            Action::ProductionRelease,
            "po-1",
            revision,
            total,
            "2026-01-07T09:02:00Z",
        );
        approve(engine, "ap-prod", "2026-01-07T09:03:00Z");
        engine
            .start_production(
                "po-1",
                "ap-prod",
                &warehouse(),
                "prod-1",
                "2026-01-07T09:04:00Z",
            )
            .unwrap();
        engine
            .complete_production("po-1", "prod-done", "2026-01-08T09:00:00Z")
            .unwrap();
    }

    fn ready_to_ship(engine: &mut FulfillmentEngine) {
        create_sent(engine);
        samples_and_production(engine);
    }

    fn dispatch_and_deliver(engine: &mut FulfillmentEngine) {
        let revision = engine.order("po-1").unwrap().revision();
        request_approval(
            engine,
            "ap-ship",
            Action::ShipmentDispatch,
            "po-1",
            revision,
            20_000,
            "2026-01-09T09:00:00Z",
        );
        approve(engine, "ap-ship", "2026-01-09T09:01:00Z");
        engine
            .create_shipment(
                "po-1",
                &[("l1".to_string(), 10), ("l2".to_string(), 5)],
                "sh-1",
                "ship-1",
                "2026-01-09T09:02:00Z",
            )
            .unwrap();
        engine
            .dispatch_shipment(
                "sh-1",
                "ap-ship",
                &warehouse(),
                "ship-dispatch",
                "2026-01-10T09:00:00Z",
            )
            .unwrap();
        engine
            .confirm_delivery(
                "del-1",
                "sh-1",
                &[("l1".to_string(), 10), ("l2".to_string(), 5)],
                "del-1",
                "2026-01-11T09:00:00Z",
            )
            .unwrap();
    }

    #[test]
    fn order_totals_use_common_helpers() {
        let mut engine = FulfillmentEngine::new();
        let order = engine
            .create_order(spec(), "2026-01-05T09:00:00Z", "create-1")
            .unwrap();
        assert_eq!(order.subtotal().unwrap().minor_units, 20_000);
        assert_eq!(order.totals().unwrap().minor_units, 20_800);
        assert_eq!(order.line("l1").unwrap().extended_minor().unwrap(), 10_000);
        assert_eq!(order.line("l2").unwrap().extended_minor().unwrap(), 10_000);
    }

    #[test]
    fn partial_and_full_allocation_then_over_allocation_rejected() {
        let mut engine = FulfillmentEngine::new();
        ready_to_ship(&mut engine);

        engine
            .create_shipment(
                "po-1",
                &[("l1".to_string(), 4), ("l2".to_string(), 2)],
                "sh-part",
                "ship-part",
                "2026-01-09T09:00:00Z",
            )
            .unwrap();
        let partial = reconcile(&engine, "po-1").unwrap();
        let l1 = partial
            .lines
            .iter()
            .find(|line| line.order_line_id == "l1")
            .unwrap();
        let l2 = partial
            .lines
            .iter()
            .find(|line| line.order_line_id == "l2")
            .unwrap();
        assert_eq!(l1.shipped_qty, 4);
        assert_eq!(l1.open_qty, 6);
        assert_eq!(l2.shipped_qty, 2);
        assert_eq!(l2.open_qty, 3);
        assert_eq!(partial.shipped_total.minor_units, 8_000);

        engine
            .create_shipment(
                "po-1",
                &[("l1".to_string(), 6), ("l2".to_string(), 3)],
                "sh-full",
                "ship-full",
                "2026-01-09T10:00:00Z",
            )
            .unwrap();
        let full = reconcile(&engine, "po-1").unwrap();
        assert_eq!(full.shipped_total.minor_units, 20_000);
        assert!(full.lines.iter().all(|line| line.open_qty == 0));

        let over = engine.create_shipment(
            "po-1",
            &[("l1".to_string(), 1)],
            "sh-over",
            "ship-over",
            "2026-01-09T11:00:00Z",
        );
        assert!(matches!(over, Err(DomainError::Conflict(_))));
        assert_eq!(engine.shipments().len(), 2);
    }

    #[test]
    fn missing_or_unapproved_sample_blocks_production() {
        let mut engine = FulfillmentEngine::new();
        create_sent(&mut engine);

        let no_samples = engine.start_production(
            "po-1",
            "ap-none",
            &warehouse(),
            "prod-1",
            "2026-01-07T09:00:00Z",
        );
        assert!(matches!(no_samples, Err(DomainError::GuardFailed(_))));

        engine
            .request_sample("po-1", "l1", 2, "s1", "sample-1", "2026-01-06T09:00:00Z")
            .unwrap();
        let one_sample = engine.start_production(
            "po-1",
            "ap-none",
            &warehouse(),
            "prod-1",
            "2026-01-07T09:01:00Z",
        );
        assert!(matches!(one_sample, Err(DomainError::GuardFailed(_))));

        engine
            .approve_sample("s1", &qa(), "sample-ok-1", "2026-01-07T09:02:00Z")
            .unwrap();
        let still_missing = engine.start_production(
            "po-1",
            "ap-none",
            &warehouse(),
            "prod-1",
            "2026-01-07T09:03:00Z",
        );
        assert!(matches!(still_missing, Err(DomainError::GuardFailed(_))));

        engine
            .request_sample("po-1", "l2", 1, "s2", "sample-2", "2026-01-07T09:04:00Z")
            .unwrap();
        engine
            .approve_sample("s2", &qa(), "sample-ok-2", "2026-01-07T09:05:00Z")
            .unwrap();
        let revision = engine.order("po-1").unwrap().revision();
        let total = engine.order("po-1").unwrap().totals().unwrap().minor_units;
        request_approval(
            &mut engine,
            "ap-prod",
            Action::ProductionRelease,
            "po-1",
            revision,
            total,
            "2026-01-07T09:06:00Z",
        );
        approve(&mut engine, "ap-prod", "2026-01-07T09:07:00Z");
        engine
            .start_production(
                "po-1",
                "ap-prod",
                &warehouse(),
                "prod-2",
                "2026-01-07T09:08:00Z",
            )
            .unwrap();
        assert_eq!(engine.order("po-1").unwrap().state(), ORDER_IN_PRODUCTION);
    }

    #[test]
    fn full_flow_transitions_and_reconciliation() {
        let mut engine = FulfillmentEngine::new();
        ready_to_ship(&mut engine);
        assert_eq!(engine.order("po-1").unwrap().state(), ORDER_IN_PRODUCTION);

        dispatch_and_deliver(&mut engine);
        assert_eq!(engine.order("po-1").unwrap().state(), ORDER_DELIVERED);
        assert_eq!(engine.shipment("sh-1").unwrap().status, SHIPMENT_DELIVERED);

        let reconciliation = reconcile(&engine, "po-1").unwrap();
        assert!(reconciliation.lines.iter().all(|line| line.open_qty == 0));
        assert_eq!(reconciliation.net_minor, 20_800);
        assert_eq!(reconciliation.shipped_total.minor_units, 20_000);
        assert_eq!(reconciliation.delivered_total.minor_units, 20_000);

        engine
            .close_order("po-1", &buyer(), "close-1", "2026-01-12T09:00:00Z")
            .unwrap();
        assert_eq!(engine.order("po-1").unwrap().state(), ORDER_CLOSED);
        let states: Vec<&str> = engine
            .order("po-1")
            .unwrap()
            .history
            .iter()
            .map(|record| record.to.as_str())
            .collect();
        assert_eq!(
            states,
            vec![
                ORDER_SENT,
                ORDER_SAMPLE_REQUESTED,
                ORDER_SAMPLE_APPROVED,
                ORDER_IN_PRODUCTION,
                ORDER_SHIPPED,
                ORDER_DELIVERED,
                ORDER_CLOSED,
            ]
        );
    }

    #[test]
    fn return_refund_reconciliation() {
        let mut engine = FulfillmentEngine::new();
        ready_to_ship(&mut engine);
        dispatch_and_deliver(&mut engine);
        let revision = engine.order("po-1").unwrap().revision();
        request_approval(
            &mut engine,
            "ap-return",
            Action::AcceptVariance,
            "po-1",
            revision,
            1_000,
            "2026-01-11T09:00:00Z",
        );
        approve(&mut engine, "ap-return", "2026-01-11T09:01:00Z");
        engine
            .request_return(
                "po-1",
                &[("l1".to_string(), 1)],
                "damaged in transit",
                "ret-1",
                "ret-1-key",
                "2026-01-11T09:02:00Z",
            )
            .unwrap();
        engine
            .approve_return(
                "ret-1",
                "ap-return",
                &approver(),
                "ret-approve",
                "2026-01-11T09:03:00Z",
            )
            .unwrap();
        engine
            .refund_return("ret-1", &buyer(), "ret-refund", "2026-01-11T09:04:00Z")
            .unwrap();

        let reconciliation = reconcile(&engine, "po-1").unwrap();
        assert_eq!(reconciliation.returned_total.minor_units, 1_000);
        assert_eq!(reconciliation.refunded_total.minor_units, 1_000);
        assert_eq!(reconciliation.net_minor, 20_800 - 1_000);
        let l1 = reconciliation
            .lines
            .iter()
            .find(|line| line.order_line_id == "l1")
            .unwrap();
        assert_eq!(l1.returned_qty, 1);
        assert_eq!(l1.open_qty, 0);
        assert_eq!(engine.order("po-1").unwrap().state(), ORDER_RETURNED);
    }

    #[test]
    fn over_return_rejected() {
        let mut engine = FulfillmentEngine::new();
        ready_to_ship(&mut engine);
        dispatch_and_deliver(&mut engine);
        let over = engine.request_return(
            "po-1",
            &[("l1".to_string(), 11)],
            "too many",
            "ret-over",
            "ret-over-key",
            "2026-01-11T09:00:00Z",
        );
        assert!(matches!(over, Err(DomainError::Conflict(_))));
        assert!(engine.return_request("ret-over").is_none());
    }

    #[test]
    fn send_requires_approval_and_denied_blocks() {
        let mut engine = FulfillmentEngine::new();
        engine
            .create_order(spec(), "2026-01-05T09:00:00Z", "create-1")
            .unwrap();
        let total = engine.order("po-1").unwrap().totals().unwrap().minor_units;
        request_approval(
            &mut engine,
            "ap-po",
            Action::PoSubmission,
            "po-1",
            0,
            total,
            "2026-01-05T09:01:00Z",
        );
        let missing = engine.send_po("po-1", "ap-po", &buyer(), "send-1", "2026-01-05T09:02:00Z");
        assert!(matches!(missing, Err(DomainError::ApprovalRequired(_))));

        deny(&mut engine, "ap-po", "2026-01-05T09:03:00Z");
        let denied = engine.send_po("po-1", "ap-po", &buyer(), "send-2", "2026-01-05T09:04:00Z");
        assert!(matches!(denied, Err(DomainError::ApprovalDenied(_))));
        assert_eq!(engine.order("po-1").unwrap().state(), ORDER_DRAFT);
    }

    #[test]
    fn dispatch_requires_shipment_approval_and_denied_blocks() {
        let mut engine = FulfillmentEngine::new();
        ready_to_ship(&mut engine);
        engine
            .create_shipment(
                "po-1",
                &[("l1".to_string(), 10), ("l2".to_string(), 5)],
                "sh-1",
                "ship-1",
                "2026-01-09T09:00:00Z",
            )
            .unwrap();

        let revision = engine.order("po-1").unwrap().revision();
        request_approval(
            &mut engine,
            "ap-ship",
            Action::ShipmentDispatch,
            "po-1",
            revision,
            20_000,
            "2026-01-10T09:01:00Z",
        );
        let missing = engine.dispatch_shipment(
            "sh-1",
            "ap-ship",
            &warehouse(),
            "dispatch-1",
            "2026-01-10T09:02:00Z",
        );
        assert!(matches!(missing, Err(DomainError::ApprovalRequired(_))));

        deny(&mut engine, "ap-ship", "2026-01-10T09:03:00Z");
        let denied = engine.dispatch_shipment(
            "sh-1",
            "ap-ship",
            &warehouse(),
            "dispatch-2",
            "2026-01-10T09:04:00Z",
        );
        assert!(matches!(denied, Err(DomainError::ApprovalDenied(_))));
        assert_eq!(engine.shipment("sh-1").unwrap().status, SHIPMENT_PLANNED);
    }

    #[test]
    fn invalid_transitions_rejected() {
        let mut engine = FulfillmentEngine::new();
        engine
            .create_order(spec(), "2026-01-05T09:00:00Z", "create-1")
            .unwrap();

        let close_draft = engine.close_order("po-1", &buyer(), "close-1", "2026-01-05T09:01:00Z");
        assert!(matches!(
            close_draft,
            Err(DomainError::InvalidTransition { .. })
        ));

        let start_draft = engine.start_production(
            "po-1",
            "ap-none",
            &warehouse(),
            "prod-1",
            "2026-01-05T09:02:00Z",
        );
        assert!(matches!(
            start_draft,
            Err(DomainError::InvalidTransition { .. })
        ));

        engine
            .cancel_order("po-1", &buyer(), "cancel-1", "2026-01-05T09:03:00Z")
            .unwrap();
        let cancel_again =
            engine.cancel_order("po-1", &buyer(), "cancel-2", "2026-01-05T09:04:00Z");
        assert!(matches!(
            cancel_again,
            Err(DomainError::InvalidTransition { .. })
        ));
        let close_cancelled =
            engine.close_order("po-1", &buyer(), "close-2", "2026-01-05T09:05:00Z");
        assert!(matches!(
            close_cancelled,
            Err(DomainError::InvalidTransition { .. })
        ));
    }

    #[test]
    fn idempotent_order_creation_adds_one_ledger_entry() {
        let mut engine = FulfillmentEngine::new();
        let first = engine
            .create_order(spec(), "2026-01-05T09:00:00Z", "create-1")
            .unwrap();
        let replay = engine
            .create_order(spec(), "2026-01-05T09:01:00Z", "create-1")
            .unwrap();
        assert_eq!(first.id, replay.id);
        assert_eq!(engine.ledger().len(), 1);
        assert_eq!(engine.ledger()[0].kind, LedgerKind::OrderIssued);
    }

    #[test]
    fn idempotent_dispatch_adds_no_second_ledger_entry() {
        let mut engine = FulfillmentEngine::new();
        ready_to_ship(&mut engine);
        let revision = engine.order("po-1").unwrap().revision();
        request_approval(
            &mut engine,
            "ap-ship",
            Action::ShipmentDispatch,
            "po-1",
            revision,
            20_000,
            "2026-01-09T09:00:00Z",
        );
        approve(&mut engine, "ap-ship", "2026-01-09T09:01:00Z");
        engine
            .create_shipment(
                "po-1",
                &[("l1".to_string(), 10), ("l2".to_string(), 5)],
                "sh-1",
                "ship-1",
                "2026-01-09T09:02:00Z",
            )
            .unwrap();
        let ledger_len = engine.ledger().len();
        engine
            .dispatch_shipment(
                "sh-1",
                "ap-ship",
                &warehouse(),
                "ship-dispatch",
                "2026-01-10T09:00:00Z",
            )
            .unwrap();
        assert_eq!(engine.ledger().len(), ledger_len + 1);
        let replay = engine
            .dispatch_shipment(
                "sh-1",
                "ap-ship",
                &warehouse(),
                "ship-dispatch",
                "2026-01-10T09:01:00Z",
            )
            .unwrap();
        assert_eq!(replay.status, SHIPMENT_DISPATCHED);
        assert_eq!(engine.ledger().len(), ledger_len + 1);
    }

    #[test]
    fn supplier_performance_metrics_are_deterministic() {
        let records = vec![
            DeliveryRecord {
                po_id: "p1".to_string(),
                supplier_id: "s1".to_string(),
                ordered_qty: 100,
                delivered_qty: 100,
                returned_qty: 0,
                scheduled_date: "2026-01-01".to_string(),
                delivered_date: "2026-01-03".to_string(),
            },
            DeliveryRecord {
                po_id: "p2".to_string(),
                supplier_id: "s1".to_string(),
                ordered_qty: 100,
                delivered_qty: 100,
                returned_qty: 0,
                scheduled_date: "2026-01-05".to_string(),
                delivered_date: "2026-01-05".to_string(),
            },
            DeliveryRecord {
                po_id: "p3".to_string(),
                supplier_id: "s1".to_string(),
                ordered_qty: 100,
                delivered_qty: 50,
                returned_qty: 0,
                scheduled_date: "2026-01-07".to_string(),
                delivered_date: "2026-01-09".to_string(),
            },
            DeliveryRecord {
                po_id: "p4".to_string(),
                supplier_id: "s1".to_string(),
                ordered_qty: 100,
                delivered_qty: 100,
                returned_qty: 10,
                scheduled_date: "2026-01-10".to_string(),
                delivered_date: "2026-01-10".to_string(),
            },
            DeliveryRecord {
                po_id: "p5".to_string(),
                supplier_id: "s2".to_string(),
                ordered_qty: 10,
                delivered_qty: 10,
                returned_qty: 0,
                scheduled_date: "2026-02-01".to_string(),
                delivered_date: "2026-02-01".to_string(),
            },
        ];

        let metrics = supplier_performance(&records).unwrap();
        assert_eq!(metrics.len(), 2);
        assert_eq!(metrics[0].supplier_id, "s1");
        assert_eq!(metrics[1].supplier_id, "s2");

        let s1 = &metrics[0];
        assert_eq!(s1.order_count, 4);
        assert_eq!(s1.on_time_orders, 2);
        assert_eq!(s1.on_time_rate_bps, 5_000);
        assert_eq!(s1.fill_rate_bps, 8_750);
        assert_eq!(s1.return_rate_bps, 285);
        assert_eq!(s1.perfect_order_rate_bps, 2_500);
        assert_eq!(s1.average_lead_time_days, 1);
        assert_eq!(s1.assessment, SupplierAssessment::NeedsImprovement);

        let s2 = &metrics[1];
        assert_eq!(s2.perfect_order_rate_bps, 10_000);
        assert_eq!(s2.fill_rate_bps, 10_000);
        assert_eq!(s2.return_rate_bps, 0);
        assert_eq!(s2.assessment, SupplierAssessment::Preferred);
    }

    #[test]
    fn supplier_performance_rejects_impossible_records() {
        let records = vec![DeliveryRecord {
            po_id: "p1".to_string(),
            supplier_id: "s1".to_string(),
            ordered_qty: 100,
            delivered_qty: 101,
            returned_qty: 0,
            scheduled_date: "2026-01-01".to_string(),
            delivered_date: "2026-01-02".to_string(),
        }];
        assert!(matches!(
            supplier_performance(&records),
            Err(DomainError::Validation(_))
        ));

        let empty: Vec<DeliveryRecord> = Vec::new();
        assert!(matches!(
            supplier_performance(&empty),
            Err(DomainError::InsufficientData(_))
        ));
    }

    #[test]
    fn simulator_happy_path_produces_events_ledger_and_reconciliation() {
        let outcome = run_scenario(&Scenario::happy_path());
        assert!(outcome.success, "error: {:?}", outcome.error);
        assert_eq!(outcome.completed_steps, outcome.total_steps);
        assert_eq!(
            outcome
                .final_states
                .get("order:po-happy")
                .map(String::as_str),
            Some(ORDER_CLOSED)
        );
        assert_eq!(
            outcome
                .final_states
                .get("shipment:ship-1")
                .map(String::as_str),
            Some(SHIPMENT_DELIVERED)
        );
        assert_eq!(
            outcome
                .final_states
                .get("return:return-1")
                .map(String::as_str),
            Some(RETURN_REFUNDED)
        );
        assert!(!outcome.events.is_empty());
        assert!(outcome
            .ledger
            .iter()
            .any(|entry| entry.kind == LedgerKind::RefundIssued && entry.amount_minor == 1_000));
        let reconciliation = outcome.reconciliation.as_ref().unwrap();
        assert_eq!(reconciliation.net_minor, 20_800 - 1_000);
        assert_eq!(reconciliation.returned_total.minor_units, 1_000);
        assert_eq!(reconciliation.refunded_total.minor_units, 1_000);
    }

    #[test]
    fn simulator_reports_first_failure_and_partial_ledger() {
        let scenario = Scenario {
            buyer: buyer(),
            approver: approver(),
            warehouse: warehouse(),
            steps: vec![
                ScenarioStep {
                    at: "2026-01-05T09:00:00Z".to_string(),
                    action: ScenarioAction::CreateOrder {
                        spec: spec(),
                        idempotency_key: "create-1".to_string(),
                    },
                },
                ScenarioStep {
                    at: "2026-01-05T09:01:00Z".to_string(),
                    action: ScenarioAction::RequestApproval {
                        approval_id: "ap-missing".to_string(),
                        action: Action::PoSubmission,
                        entity_type: "purchase_order".to_string(),
                        entity_id: "po-1".to_string(),
                        revision: 0,
                        amount_minor: 20_800,
                        currency: "USD".to_string(),
                        approver_id: "manager-1".to_string(),
                        expires_at: "2026-01-12T09:01:00Z".to_string(),
                    },
                },
                ScenarioStep {
                    at: "2026-01-05T09:02:00Z".to_string(),
                    action: ScenarioAction::SendPo {
                        po_id: "po-1".to_string(),
                        approval_id: "ap-missing".to_string(),
                        idempotency_key: "send-1".to_string(),
                    },
                },
            ],
        };
        let outcome = run_scenario(&scenario);
        assert!(!outcome.success);
        assert_eq!(outcome.completed_steps, 2);
        assert!(matches!(
            outcome.error,
            Some(DomainError::ApprovalRequired(_))
        ));
        assert_eq!(
            outcome.final_states.get("order:po-1").map(String::as_str),
            Some(ORDER_DRAFT)
        );
        assert_eq!(outcome.ledger.len(), 1);
    }

    #[test]
    fn simulator_replays_idempotent_create_without_extra_ledger() {
        let scenario = Scenario {
            buyer: buyer(),
            approver: approver(),
            warehouse: warehouse(),
            steps: vec![
                ScenarioStep {
                    at: "2026-01-05T09:00:00Z".to_string(),
                    action: ScenarioAction::CreateOrder {
                        spec: spec(),
                        idempotency_key: "create-1".to_string(),
                    },
                },
                ScenarioStep {
                    at: "2026-01-05T09:01:00Z".to_string(),
                    action: ScenarioAction::CreateOrder {
                        spec: spec(),
                        idempotency_key: "create-1".to_string(),
                    },
                },
                ScenarioStep {
                    at: "2026-01-05T09:02:00Z".to_string(),
                    action: ScenarioAction::CancelOrder {
                        po_id: "po-1".to_string(),
                        idempotency_key: "cancel-1".to_string(),
                    },
                },
            ],
        };
        let outcome = run_scenario(&scenario);
        assert!(outcome.success, "error: {:?}", outcome.error);
        assert_eq!(outcome.completed_steps, 3);
        assert_eq!(outcome.ledger.len(), 1);
        assert_eq!(
            outcome.final_states.get("order:po-1").map(String::as_str),
            Some(ORDER_CANCELLED)
        );
    }
}
