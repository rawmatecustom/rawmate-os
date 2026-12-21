//! Deterministic, fully offline mock purchase walkthrough for `rawmate demo buy`.
//!
//! The demo drives the real directory, approval, and event-emission tools with a
//! scripted buyer. Supplier records come from the local directory snapshot; the
//! quotation, award, order, delivery, return, and refund are scripted mock
//! objects. No LLM, network tool (`http_get`), Supabase sync, or paid API is
//! used, and no external provider is contacted.
//!
//! Determinism: fixed simulated clock, UUIDv5 IDs derived from stable seeds, and
//! integer-cent pricing derived from a deterministic supplier hash. Re-running
//! with the same snapshot and decision produces the same JSON timeline.

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rawmate_agent_sdk::{ApprovalGate, Tool, ToolContext};
use rawmate_config::Config;
use rawmate_directory::DirectoryIndex;
use rawmate_runtime::MemoryEventSink;
use rawmate_tools::{CompanyProfileTool, DirectorySearchTool, EmitEventTool, RequestApprovalTool};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

const SCENARIO: &str = "hotel-toiletries-400rooms-12mo";
const DEMO_QUERY: &str = "hotel soap toiletries";
const FIXED_CLOCK: &str = "2026-12-21T09:00:00Z";
const CURRENCY: &str = "USD";
const APPROVAL_THRESHOLD_CENTS: u64 = 1_000_000; // $10,000.00
const DEMO_NAMESPACE: &str = "b3a1e0d6-5f6c-4a2e-9f0b-2c7d8e1a4c55";
const RETURN_UNITS: u32 = 500;
const SHORTLIST_SIZE: usize = 3;

/// The scripted mock requisition: four SKUs, one 12-month hotel replenishment.
const SKUS: [Sku; 4] = [
    Sku {
        id: "hotel-soap-100ml",
        name: "Hotel soap 100 mL",
        quantity: 12_000,
        unit_cents: 45,
    },
    Sku {
        id: "shampoo-200ml",
        name: "Shampoo 200 mL",
        quantity: 8_000,
        unit_cents: 65,
    },
    Sku {
        id: "conditioner-200ml",
        name: "Conditioner 200 mL",
        quantity: 8_000,
        unit_cents: 70,
    },
    Sku {
        id: "body-wash-250ml",
        name: "Body wash 250 mL",
        quantity: 8_000,
        unit_cents: 60,
    },
];

struct Sku {
    id: &'static str,
    name: &'static str,
    quantity: u32,
    unit_cents: u64,
}

#[derive(Clone)]
struct LineItem {
    sku_id: &'static str,
    name: &'static str,
    quantity: u32,
    unit_cents: u64,
    line_cents: u64,
}

#[derive(Clone)]
struct Quote {
    quote_id: String,
    supplier_id: String,
    supplier_name: String,
    country: String,
    verified: bool,
    line_items: Vec<LineItem>,
    total_cents: u64,
    lead_time_days: u32,
}

impl Quote {
    fn to_json(&self) -> Value {
        json!({
            "quote_id": self.quote_id,
            "supplier_id": self.supplier_id,
            "supplier_name": self.supplier_name,
            "country": self.country,
            "verified": self.verified,
            "currency": CURRENCY,
            "line_items": self.line_items.iter().map(line_item_json).collect::<Vec<_>>(),
            "total_cents": self.total_cents,
            "total": money(self.total_cents),
            "lead_time_days": self.lead_time_days,
            "mock": true,
        })
    }
}

fn line_item_json(item: &LineItem) -> Value {
    json!({
        "sku_id": item.sku_id,
        "name": item.name,
        "quantity": item.quantity,
        "unit_cents": item.unit_cents,
        "unit": money(item.unit_cents),
        "line_cents": item.line_cents,
        "line_total": money(item.line_cents),
    })
}

/// A scripted human decision for the single award gate. `Prompt` uses the real
/// CLI stdin gate so interactive users get the same prompt as `rawmate run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Approve,
    Deny,
    Prompt,
}

impl Decision {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "deny" => Self::Deny,
            "prompt" => Self::Prompt,
            _ => Self::Approve,
        }
    }

    fn gate_name(self) -> &'static str {
        match self {
            Self::Approve => "scripted:approve",
            Self::Deny => "scripted:deny",
            Self::Prompt => "interactive:cli",
        }
    }
}

enum Gate {
    Scripted { approve: bool },
    Interactive,
}

impl Gate {
    fn new(decision: Decision) -> Self {
        match decision {
            Decision::Approve => Self::Scripted { approve: true },
            Decision::Deny => Self::Scripted { approve: false },
            Decision::Prompt => Self::Interactive,
        }
    }
}

#[async_trait]
impl ApprovalGate for Gate {
    async fn request(&self, action: &str, detail: &str) -> bool {
        match self {
            Gate::Scripted { approve } => *approve,
            Gate::Interactive => {
                rawmate_runtime::CliApprovalGate
                    .request(action, detail)
                    .await
            }
        }
    }
}

#[derive(Default)]
struct Timeline {
    entries: Vec<Value>,
}

impl Timeline {
    fn add(&mut self, ts: DateTime<Utc>, event: &str, status: &str, summary: &str) {
        self.entries.push(json!({
            "seq": self.entries.len() + 1,
            "ts": timestamp(ts),
            "event": event,
            "status": status,
            "summary": summary,
        }));
    }
}

struct Outcome {
    snapshot: Value,
    discovery: Value,
    quotes: Vec<Quote>,
    award_index: usize,
    award_id: String,
    approval_id: String,
    approval_action: String,
    approval_detail: String,
    gate: &'static str,
    decision: &'static str,
    requested_at: DateTime<Utc>,
    decided_at: DateTime<Utc>,
    order: Option<Value>,
    delivery: Option<Value>,
    return_id: Option<String>,
    rma: Option<String>,
    refund: Option<Value>,
    refunded_cents: u64,
}

/// Options for `rawmate demo buy`.
#[derive(Debug, Clone)]
pub struct DemoOptions {
    /// Local `.json`/`.json.gz` snapshot; defaults to the configured snapshot.
    pub snapshot: Option<PathBuf>,
    /// Scripted decision for the award gate (`approve`, `deny`, or `prompt`).
    pub decision: Decision,
    /// Print one JSON object instead of a human timeline.
    pub json: bool,
}

pub async fn run_command(cfg: &Config, opts: DemoOptions) -> Result<i32> {
    let snapshot_path = resolve_snapshot_path(cfg, opts.snapshot.as_deref())?;
    let index = Arc::new(DirectoryIndex::load(&snapshot_path).with_context(|| {
        format!(
            "failed to load directory snapshot {}",
            snapshot_path.display()
        )
    })?);
    if index.is_empty() {
        bail!("directory snapshot is empty: {}", snapshot_path.display());
    }

    let snapshot_info = json!({
        "path": snapshot_path.display().to_string(),
        "companies": index.len(),
        "version": index.version(),
        "generated_at": index.generated_at(),
    });

    let memory = super::open_memory(cfg)?;
    let sink = Arc::new(MemoryEventSink::new(memory));
    let ctx = ToolContext {
        agent_id: "rawmate-demo-buy".to_string(),
        agent_version: env!("CARGO_PKG_VERSION").to_string(),
        events: sink,
        approvals: Arc::new(Gate::new(opts.decision)),
        // Only offline tools are registered below: no http_get, no model
        // provider, no sync. The demo never calls an external service.
        http: reqwest::Client::new(),
    };

    let search_tool: Arc<dyn Tool> = Arc::new(DirectorySearchTool::new(Some(Arc::clone(&index))));
    let profile_tool: Arc<dyn Tool> = Arc::new(CompanyProfileTool::new(Some(Arc::clone(&index))));
    let emit_tool: Arc<dyn Tool> = Arc::new(EmitEventTool::new(None));
    let approval_tool: Arc<dyn Tool> = Arc::new(RequestApprovalTool);

    let base = parse_fixed_clock()?;
    let mut timeline = Timeline::default();

    // 1. Discover suppliers from the snapshot via the real directory tool.
    let search = call(
        &search_tool,
        json!({"query": DEMO_QUERY, "limit": 50}),
        &ctx,
    )
    .await?;
    let results = search
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut shortlist: Vec<Value> = Vec::new();
    for result in &results {
        let is_supplier = result
            .get("company_type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.eq_ignore_ascii_case("supplier"));
        if is_supplier {
            shortlist.push(result.clone());
            if shortlist.len() == SHORTLIST_SIZE {
                break;
            }
        }
    }
    if shortlist.is_empty() {
        bail!(
            "no suppliers matched '{DEMO_QUERY}' in {}",
            snapshot_path.display()
        );
    }

    timeline.add(
        base,
        "demo.started",
        "ok",
        "mock purchase started (fixed clock; no external calls)",
    );
    timeline.add(
        base + Duration::seconds(5),
        "directory.search",
        "ok",
        &format!(
            "directory_search {DEMO_QUERY:?} -> {} matches; shortlisted {} suppliers",
            results.len(),
            shortlist.len()
        ),
    );

    // 2. Expand the shortlist with the single-company profile tool.
    let mut suppliers: Vec<Value> = Vec::new();
    for (offset, candidate) in shortlist.iter().enumerate() {
        let id = candidate
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("directory result missing id"))?;
        let profile = call(&profile_tool, json!({"key": id}), &ctx).await?;
        if !profile
            .get("found")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            bail!("company_profile lost supplier {id} after search");
        }
        let company = profile
            .get("company")
            .cloned()
            .ok_or_else(|| anyhow!("company_profile response missing company for {id}"))?;
        let name = company
            .get("company_name")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_string();
        let country = company
            .get("country")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        suppliers.push(company);
        timeline.add(
            base + Duration::seconds(10 + i64::try_from(offset).unwrap_or(0) * 2),
            "supplier.profile",
            "ok",
            &format!("company_profile {id} -> {name} ({country})"),
        );
    }

    // 3. Create a deterministic mock quote for every shortlisted supplier.
    let mut quotes: Vec<Quote> = Vec::new();
    for (offset, company) in suppliers.iter().enumerate() {
        let supplier_id = company["id"]
            .as_str()
            .context("supplier missing id")?
            .to_string();
        let supplier_name = company["company_name"]
            .as_str()
            .context("supplier missing company_name")?
            .to_string();
        let country = company["country"]
            .as_str()
            .context("supplier missing country")?
            .to_string();
        let verified = company["verified"].as_bool().unwrap_or(false);
        let factor_bps = supplier_factor_bps(&supplier_id);
        let line_items: Vec<LineItem> = SKUS
            .iter()
            .map(|sku| {
                let unit_cents = effective_unit_cents(sku.unit_cents, factor_bps);
                LineItem {
                    sku_id: sku.id,
                    name: sku.name,
                    quantity: sku.quantity,
                    unit_cents,
                    line_cents: u64::from(sku.quantity) * unit_cents,
                }
            })
            .collect();
        let total_cents: u64 = line_items.iter().map(|item| item.line_cents).sum();
        let quote_id = demo_id(&format!("quote/{SCENARIO}/{supplier_id}"));
        let lead_time = lead_time_days(&supplier_id);
        let quote = Quote {
            quote_id,
            supplier_id,
            supplier_name,
            country,
            verified,
            line_items,
            total_cents,
            lead_time_days: lead_time,
        };
        let payload = json!({
            "mock": true,
            "mock_reason": "scripted demo pricing; no supplier quotation exists outside this mock run",
            "scenario": SCENARIO,
            "quote_id": quote.quote_id,
            "supplier_id": quote.supplier_id,
            "supplier_name": quote.supplier_name,
            "currency": CURRENCY,
            "line_items": quote.line_items.iter().map(line_item_json).collect::<Vec<_>>(),
            "total_cents": quote.total_cents,
            "total": money(quote.total_cents),
            "lead_time_days": quote.lead_time_days,
            "price_basis": "mock list price x deterministic supplier factor",
        });
        emit(
            &emit_tool,
            &ctx,
            "quote.created",
            "quote",
            &quote.quote_id,
            payload,
        )
        .await?;
        timeline.add(
            base + Duration::seconds(30 + i64::try_from(offset).unwrap_or(0) * 5),
            "quote.created",
            "ok",
            &format!(
                "mock quote {} from {} for {} (lead time {} days)",
                quote.quote_id,
                quote.supplier_name,
                money(quote.total_cents),
                quote.lead_time_days
            ),
        );
        quotes.push(quote);
    }

    // 4. Award the lowest responsive verified quote (mock rule).
    let award_index = choose_award(&quotes);
    let award_quote = &quotes[award_index];
    let award_id = demo_id(&format!("award/{SCENARIO}/{}", award_quote.quote_id));
    let approval_id = demo_id(&format!("approval/{SCENARIO}/award"));
    let approval_detail = format!(
        "MOCK award: award {} ({}) quote {} for {} USD. Need: guest toiletries for 400 rooms / 12 months. Mock lead time: {} days. Scripted mock workflow; no live supplier, quotation, order, or payment system is contacted. Approving creates a mock order inside this demo run only.",
        award_quote.supplier_name,
        award_quote.country,
        award_quote.quote_id,
        money(award_quote.total_cents),
        award_quote.lead_time_days
    );
    let requested_at = base + Duration::seconds(61);
    let decided_at = base + Duration::seconds(120);

    timeline.add(
        base + Duration::seconds(60),
        "award.pending_approval",
        "pending",
        &format!(
            "award {} prepared for {} at {}; buyer approval required (threshold {})",
            award_id,
            award_quote.supplier_name,
            money(award_quote.total_cents),
            money(APPROVAL_THRESHOLD_CENTS)
        ),
    );
    timeline.add(
        requested_at,
        "approval.requested",
        "pending",
        &format!(
            "approval {} requested for award.supplier {} (gate: {})",
            approval_id,
            money(award_quote.total_cents),
            opts.decision.gate_name()
        ),
    );

    let mut outcome = Outcome {
        snapshot: snapshot_info,
        discovery: json!({
            "query": DEMO_QUERY,
            "matches_reported": results.len(),
            "shortlist_size": shortlist.len(),
            "suppliers": suppliers.iter().map(supplier_json).collect::<Vec<_>>(),
        }),
        quotes,
        award_index,
        award_id,
        approval_id,
        approval_action: "award.supplier".to_string(),
        approval_detail,
        gate: opts.decision.gate_name(),
        decision: "pending",
        requested_at,
        decided_at,
        order: None,
        delivery: None,
        return_id: None,
        rma: None,
        refund: None,
        refunded_cents: 0,
    };
    let award_quote = outcome.quotes[outcome.award_index].clone();

    // 5. Hit the approval gate through the real request_approval tool.
    let decision = call(
        &approval_tool,
        json!({"action": outcome.approval_action, "detail": outcome.approval_detail}),
        &ctx,
    )
    .await?;
    let approved = decision
        .get("approved")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if approved {
        outcome.decision = "approved";
        timeline.add(
            decided_at,
            "approval.approved",
            "ok",
            &format!(
                "approval {} approved (gate: {}); award {} proceeds",
                outcome.approval_id, outcome.gate, outcome.award_id
            ),
        );
        emit(
            &emit_tool,
            &ctx,
            "approval.approved",
            "approval",
            &outcome.approval_id,
            json!({
                "mock": true,
                "approval_id": outcome.approval_id,
                "action": outcome.approval_action,
                "approved": true,
                "award_id": outcome.award_id,
                "quote_id": award_quote.quote_id,
                "supplier_id": award_quote.supplier_id,
                "amount_cents": award_quote.total_cents,
                "threshold_cents": APPROVAL_THRESHOLD_CENTS,
                "gate": outcome.gate,
                "decided_by": "rawmate-demo-buy",
                "decided_at": timestamp(decided_at),
            }),
        )
        .await?;
        emit(
            &emit_tool,
            &ctx,
            "award.approved",
            "award",
            &outcome.award_id,
            json!({
                "mock": true,
                "award_id": outcome.award_id,
                "approval_id": outcome.approval_id,
                "quote_id": award_quote.quote_id,
                "supplier_id": award_quote.supplier_id,
                "supplier_name": award_quote.supplier_name,
                "total_cents": award_quote.total_cents,
                "total": money(award_quote.total_cents),
                "status": "approved",
                "approved_at": timestamp(decided_at),
            }),
        )
        .await?;

        // 6. Create the mock order.
        let order_id = demo_id(&format!("order/{SCENARIO}/{}", award_quote.quote_id));
        let order_at = base + Duration::seconds(150);
        let order_payload = json!({
            "mock": true,
            "mock_reason": "scripted demo order; no order management system is contacted",
            "scenario": SCENARIO,
            "order_id": order_id,
            "award_id": outcome.award_id,
            "approval_id": outcome.approval_id,
            "quote_id": award_quote.quote_id,
            "supplier_id": award_quote.supplier_id,
            "supplier_name": award_quote.supplier_name,
            "currency": CURRENCY,
            "total_cents": award_quote.total_cents,
            "total": money(award_quote.total_cents),
            "line_items": award_quote.line_items.iter().map(line_item_json).collect::<Vec<_>>(),
            "status": "created",
            "placed_at": timestamp(order_at),
        });
        emit(
            &emit_tool,
            &ctx,
            "order.created",
            "order",
            &order_id,
            order_payload,
        )
        .await?;
        outcome.order = Some(json!({
            "order_id": order_id,
            "award_id": outcome.award_id,
            "approval_id": outcome.approval_id,
            "quote_id": award_quote.quote_id,
            "supplier_id": award_quote.supplier_id,
            "supplier_name": award_quote.supplier_name,
            "currency": CURRENCY,
            "total_cents": award_quote.total_cents,
            "total": money(award_quote.total_cents),
            "line_items": award_quote.line_items.iter().map(line_item_json).collect::<Vec<_>>(),
            "status": "created",
            "placed_at": timestamp(order_at),
            "mock": true,
        }));
        timeline.add(
            order_at,
            "order.created",
            "ok",
            &format!(
                "mock order {} created for {} at {}",
                order_id,
                award_quote.supplier_name,
                money(award_quote.total_cents)
            ),
        );

        // 7. Deliver the order after the mock lead time.
        let delivery_id = demo_id(&format!("delivery/{SCENARIO}/{order_id}"));
        let delivered_at = order_at + Duration::days(i64::from(award_quote.lead_time_days));
        let tracking = format!("MOCK-{}", delivery_id[..10].to_ascii_uppercase());
        let delivery_payload = json!({
            "mock": true,
            "mock_reason": "scripted demo delivery; no carrier or warehouse is contacted",
            "scenario": SCENARIO,
            "delivery_id": delivery_id,
            "order_id": order_id,
            "quote_id": award_quote.quote_id,
            "supplier_id": award_quote.supplier_id,
            "carrier": "Mock Carrier Logistics",
            "tracking": tracking,
            "lead_time_days": award_quote.lead_time_days,
            "delivered_at": timestamp(delivered_at),
            "status": "delivered",
        });
        emit(
            &emit_tool,
            &ctx,
            "order.delivered",
            "delivery",
            &delivery_id,
            delivery_payload,
        )
        .await?;
        outcome.delivery = Some(json!({
            "delivery_id": delivery_id,
            "order_id": order_id,
            "carrier": "Mock Carrier Logistics",
            "tracking": tracking,
            "lead_time_days": award_quote.lead_time_days,
            "delivered_at": timestamp(delivered_at),
            "status": "delivered",
            "mock": true,
        }));
        timeline.add(
            delivered_at,
            "order.delivered",
            "ok",
            &format!(
                "mock delivery {} delivered to the buyer via Mock Carrier Logistics (tracking {})",
                delivery_id, tracking
            ),
        );

        // 8. Process one return and its refund.
        let return_id = demo_id(&format!("return/{SCENARIO}/{order_id}"));
        let rma = format!("MOCK-R-{}", return_id[..8].to_ascii_uppercase());
        let return_requested_at = delivered_at + Duration::days(2);
        let item = &award_quote.line_items[0];
        let refund_cents = refund_amount_cents(RETURN_UNITS, item.unit_cents);
        let return_payload = json!({
            "mock": true,
            "mock_reason": "scripted demo return; no warehouse, carrier, or payment system is contacted",
            "scenario": SCENARIO,
            "return_id": return_id,
            "rma": rma,
            "order_id": order_id,
            "reason": "damaged in transit (mock)",
            "items": [{
                "sku_id": item.sku_id,
                "name": item.name,
                "quantity": RETURN_UNITS,
                "unit_cents": item.unit_cents,
                "amount_cents": refund_cents,
                "amount": money(refund_cents),
            }],
            "status": "requested",
            "requested_at": timestamp(return_requested_at),
        });
        emit(
            &emit_tool,
            &ctx,
            "return.requested",
            "return",
            &return_id,
            return_payload,
        )
        .await?;
        outcome.return_id = Some(return_id.clone());
        outcome.rma = Some(rma.clone());
        timeline.add(
            return_requested_at,
            "return.requested",
            "ok",
            &format!(
                "mock return {} / RMA {} requested: {} x {} (damaged in transit)",
                return_id, rma, RETURN_UNITS, item.name
            ),
        );

        let refund_id = demo_id(&format!("refund/{SCENARIO}/{return_id}"));
        let refunded_at = return_requested_at + Duration::days(1);
        let refund_payload = json!({
            "mock": true,
            "mock_reason": "scripted demo refund; no payment processor is contacted",
            "scenario": SCENARIO,
            "refund_id": refund_id,
            "return_id": return_id,
            "rma": rma,
            "order_id": order_id,
            "amount_cents": refund_cents,
            "amount": money(refund_cents),
            "method": "original_payment_mock",
            "status": "processed",
            "processed_at": timestamp(refunded_at),
        });
        emit(
            &emit_tool,
            &ctx,
            "refund.processed",
            "refund",
            &refund_id,
            refund_payload,
        )
        .await?;
        outcome.refund = Some(json!({
            "refund_id": refund_id,
            "return_id": return_id,
            "rma": rma,
            "order_id": order_id,
            "amount_cents": refund_cents,
            "amount": money(refund_cents),
            "method": "original_payment_mock",
            "status": "processed",
            "processed_at": timestamp(refunded_at),
            "items": [{
                "sku_id": item.sku_id,
                "name": item.name,
                "quantity": RETURN_UNITS,
                "unit_cents": item.unit_cents,
                "amount_cents": refund_cents,
                "amount": money(refund_cents),
            }],
            "mock": true,
        }));
        outcome.refunded_cents = refund_cents;
        timeline.add(
            refunded_at,
            "refund.processed",
            "ok",
            &format!(
                "mock refund {} processed for {} (RMA {}, order {})",
                refund_id,
                money(refund_cents),
                rma,
                order_id
            ),
        );
        timeline.add(
            refunded_at + Duration::seconds(300),
            "demo.completed",
            "ok",
            &format!(
                "mock purchase complete: awarded {}, refunded {}, net {}",
                money(award_quote.total_cents),
                money(refund_cents),
                money(award_quote.total_cents - refund_cents)
            ),
        );
    } else {
        outcome.decision = "denied";
        timeline.add(
            decided_at,
            "approval.denied",
            "denied",
            &format!(
                "approval {} denied (gate: {}); no order, delivery, or refund created",
                outcome.approval_id, outcome.gate
            ),
        );
        emit(
            &emit_tool,
            &ctx,
            "approval.denied",
            "approval",
            &outcome.approval_id,
            json!({
                "mock": true,
                "approval_id": outcome.approval_id,
                "action": outcome.approval_action,
                "approved": false,
                "award_id": outcome.award_id,
                "quote_id": award_quote.quote_id,
                "supplier_id": award_quote.supplier_id,
                "amount_cents": award_quote.total_cents,
                "threshold_cents": APPROVAL_THRESHOLD_CENTS,
                "gate": outcome.gate,
                "decided_by": "rawmate-demo-buy",
                "decided_at": timestamp(decided_at),
            }),
        )
        .await?;
        emit(
            &emit_tool,
            &ctx,
            "award.rejected",
            "award",
            &outcome.award_id,
            json!({
                "mock": true,
                "award_id": outcome.award_id,
                "approval_id": outcome.approval_id,
                "quote_id": award_quote.quote_id,
                "supplier_id": award_quote.supplier_id,
                "total_cents": award_quote.total_cents,
                "total": money(award_quote.total_cents),
                "status": "rejected",
                "rejection_reason": "approval_denied",
            }),
        )
        .await?;
        timeline.add(
            decided_at + Duration::seconds(5),
            "award.rejected",
            "denied",
            &format!(
                "award {} rejected; no order, delivery, or refund created",
                outcome.award_id
            ),
        );
        timeline.add(
            decided_at + Duration::seconds(10),
            "demo.aborted",
            "denied",
            "mock purchase stopped at the approval gate (exit 2)",
        );
    }

    let status = if outcome.decision == "approved" {
        "completed"
    } else {
        "approval_denied"
    };
    let exit_code = if status == "completed" { 0 } else { 2 };
    let report = build_report(&outcome, &timeline, status, exit_code);
    print_report(&report, opts.json)?;
    Ok(exit_code)
}

fn build_report(outcome: &Outcome, timeline: &Timeline, status: &str, exit_code: i32) -> Value {
    let quote = &outcome.quotes[outcome.award_index];
    let awarded_cents = if outcome.decision == "approved" {
        quote.total_cents
    } else {
        0
    };
    let refunded_cents = outcome.refunded_cents;
    json!({
        "command": "rawmate demo buy",
        "mode": "mock",
        "mock": true,
        "mock_disclaimer": "Supplier records come from the local snapshot; quotes, award, order, delivery, return, and refund are scripted mock objects. No external provider, Supabase sync, or paid API is used.",
        "providers": "none",
        "llm": "not used (scripted mock workflow)",
        "external_calls": [],
        "tools_registered": [
            "directory_search",
            "company_profile",
            "request_approval",
            "emit_event"
        ],
        "determinism": {
            "clock": FIXED_CLOCK,
            "ids": "uuid-v5 from stable seeds",
            "pricing": "integer cents from a deterministic supplier hash",
            "note": "event observed_at timestamps use wall-clock time; the printed timeline uses the fixed clock"
        },
        "scenario": {
            "id": SCENARIO,
            "label": "Guest toiletries for 400 rooms / 12 months",
            "need": "Mock requisition: guest toiletries (soap, shampoo, conditioner, body wash) for 400 hotel rooms for 12 months.",
            "units": SKUS.iter().map(|sku| sku.quantity).sum::<u32>(),
            "currency": CURRENCY,
            "approval_threshold_cents": APPROVAL_THRESHOLD_CENTS,
            "approval_threshold": money(APPROVAL_THRESHOLD_CENTS),
        },
        "snapshot": outcome.snapshot,
        "discovery": outcome.discovery,
        "quotes": outcome.quotes.iter().map(Quote::to_json).collect::<Vec<_>>(),
        "award": json!({
            "award_id": outcome.award_id,
            "quote_id": quote.quote_id,
            "supplier_id": quote.supplier_id,
            "supplier_name": quote.supplier_name,
            "country": quote.country,
            "total_cents": quote.total_cents,
            "total": money(quote.total_cents),
            "status": if outcome.decision == "approved" { "approved" } else { "rejected" },
            "approval_id": outcome.approval_id,
            "mock": true,
        }),
        "approval": json!({
            "approval_id": outcome.approval_id,
            "action": outcome.approval_action,
            "decision": outcome.decision,
            "gate": outcome.gate,
            "amount_cents": quote.total_cents,
            "amount": money(quote.total_cents),
            "threshold_cents": APPROVAL_THRESHOLD_CENTS,
            "threshold": money(APPROVAL_THRESHOLD_CENTS),
            "award_id": outcome.award_id,
            "quote_id": quote.quote_id,
            "supplier_id": quote.supplier_id,
            "detail": outcome.approval_detail,
            "requested_at": timestamp(outcome.requested_at),
            "decided_at": timestamp(outcome.decided_at),
            "mock": true,
        }),
        "order": outcome.order,
        "delivery": outcome.delivery,
        "return": {
            "return_id": outcome.return_id,
            "rma": outcome.rma,
            "order_id": outcome.order.as_ref().and_then(|order| order["order_id"].as_str()),
        },
        "refund": outcome.refund,
        "totals": {
            "awarded_cents": awarded_cents,
            "awarded": money(awarded_cents),
            "refunded_cents": refunded_cents,
            "refunded": money(refunded_cents),
            "net_cents": awarded_cents - refunded_cents,
            "net": money(awarded_cents - refunded_cents),
        },
        "timeline": timeline.entries,
        "status": status,
        "exit_code": exit_code,
    })
}

fn resolve_snapshot_path(cfg: &Config, explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    super::directory_snapshot_path(cfg)
        .with_context(|| {
            "demo buy needs a directory snapshot; pass --snapshot PATH or set [directory] snapshot_path / RAWMATE_DIRECTORY_SNAPSHOT"
        })
}

fn parse_fixed_clock() -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(FIXED_CLOCK)
        .context("invalid fixed demo clock")
        .map(|timestamp| timestamp.with_timezone(&Utc))
}

fn money(cents: u64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}

fn refund_amount_cents(units: u32, unit_cents: u64) -> u64 {
    u64::from(units) * unit_cents
}

fn effective_unit_cents(base_cents: u64, factor_bps: u64) -> u64 {
    (base_cents * factor_bps + 5_000) / 10_000
}

/// Deterministic 9.40%–10.299% price factor per supplier.
fn supplier_factor_bps(supplier_id: &str) -> u64 {
    9_400 + (fnv1a(supplier_id.as_bytes()) % 900)
}

fn lead_time_days(supplier_id: &str) -> u32 {
    7 + (fnv1a(supplier_id.as_bytes()) % 14) as u32
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

fn demo_id(seed: &str) -> String {
    let namespace = Uuid::parse_str(DEMO_NAMESPACE).expect("static demo namespace is valid");
    Uuid::new_v5(&namespace, seed.as_bytes()).to_string()
}

/// Lowest verified quote; ties by supplier name (case-insensitive). Falls back
/// to the lowest quote when no supplier is verified.
fn choose_award(quotes: &[Quote]) -> usize {
    let lowest = |only_verified: bool| {
        quotes
            .iter()
            .enumerate()
            .filter(|(_, quote)| !only_verified || quote.verified)
            .min_by_key(|(_, quote)| (quote.total_cents, quote.supplier_name.to_lowercase()))
            .map(|(index, _)| index)
    };
    lowest(true)
        .or_else(|| lowest(false))
        .expect("demo needs at least one quote")
}

fn supplier_json(company: &Value) -> Value {
    json!({
        "id": company["id"],
        "slug": company["slug"],
        "name": company["company_name"],
        "company_type": company["company_type"],
        "country": company["country"],
        "verified": company["verified"],
        "website": company["website"],
        "categories": company["categories"],
    })
}

async fn call(tool: &Arc<dyn Tool>, args: Value, ctx: &ToolContext) -> Result<Value> {
    tool.execute(args, ctx)
        .await
        .map_err(|error| anyhow!("tool '{}' failed: {error}", tool.name()))
}

async fn emit(
    tool: &Arc<dyn Tool>,
    ctx: &ToolContext,
    event_type: &str,
    entity_type: &str,
    entity_id: &str,
    payload: Value,
) -> Result<Value> {
    call(
        tool,
        json!({
            "event_type": event_type,
            "entity_type": entity_type,
            "entity_id": entity_id,
            "payload": payload,
            "visibility": "private",
            "license_scope": "private",
            "inferred": true,
        }),
        ctx,
    )
    .await
}

fn timestamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn print_report(report: &Value, as_json: bool) -> Result<()> {
    if as_json {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }

    let snapshot = &report["snapshot"];
    let scenario = &report["scenario"];
    println!("rawmate demo buy — MOCK scripted workflow (offline; no LLM, http_get, Supabase sync, or paid APIs)");
    println!(
        "snapshot: {} — {} companies (version {}, generated {})",
        snapshot["path"].as_str().unwrap_or("-"),
        snapshot["companies"].as_u64().unwrap_or(0),
        snapshot["version"]
            .as_u64()
            .map(|v| v.to_string())
            .unwrap_or_else(|| "?".to_string()),
        snapshot["generated_at"].as_str().unwrap_or("unknown"),
    );
    println!(
        "scenario: {} — {} ({} units, mock requisition)",
        scenario["id"].as_str().unwrap_or(SCENARIO),
        scenario["label"].as_str().unwrap_or("mock purchase"),
        scenario["units"].as_u64().unwrap_or(0),
    );
    println!();

    for entry in report["timeline"].as_array().into_iter().flatten() {
        println!(
            "{:>2}  {}  {:<24} {:<8} {}",
            entry["seq"].as_u64().unwrap_or(0),
            entry["ts"].as_str().unwrap_or_default(),
            entry["event"].as_str().unwrap_or_default(),
            entry["status"].as_str().unwrap_or_default(),
            entry["summary"].as_str().unwrap_or_default(),
        );
    }

    println!();
    match report["status"].as_str() {
        Some("completed") => println!(
            "status: completed — award {} approved, order {} created and delivered, refund {} processed (exit 0)",
            report["award"]["award_id"].as_str().unwrap_or("-"),
            report["order"]["order_id"].as_str().unwrap_or("-"),
            report["refund"]["refund_id"].as_str().unwrap_or("-"),
        ),
        _ => println!(
            "status: approval_denied — award rejected; no order, delivery, or refund created (exit 2)"
        ),
    }
    println!(
        "totals: awarded {} | refunded {} | net {}",
        report["totals"]["awarded"].as_str().unwrap_or("$0.00"),
        report["totals"]["refunded"].as_str().unwrap_or("$0.00"),
        report["totals"]["net"].as_str().unwrap_or("$0.00"),
    );
    println!(
        "note: only company records come from the snapshot; quotes, award, order, delivery, return, and refund are mock data."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(name: &str, total: u64, verified: bool) -> Quote {
        Quote {
            quote_id: demo_id(&format!("test/{name}")),
            supplier_id: demo_id(&format!("test-supplier/{name}")),
            supplier_name: name.to_string(),
            country: "US".to_string(),
            verified,
            line_items: Vec::new(),
            total_cents: total,
            lead_time_days: 7,
        }
    }

    #[test]
    fn award_prefers_lowest_verified_quote() {
        let quotes = vec![
            quote("Beta", 100, false),
            quote("Alpha", 300, true),
            quote("Gamma", 200, true),
        ];
        assert_eq!(choose_award(&quotes), 2);
    }

    #[test]
    fn award_falls_back_when_nobody_is_verified() {
        let quotes = vec![quote("Beta", 100, false), quote("Alpha", 300, false)];
        assert_eq!(choose_award(&quotes), 0);
    }

    #[test]
    fn demo_ids_are_deterministic() {
        assert_eq!(demo_id("quote/test/a"), demo_id("quote/test/a"));
        assert_ne!(demo_id("quote/test/a"), demo_id("quote/test/b"));
    }

    #[test]
    fn supplier_factor_is_deterministic_and_bounded() {
        let id = "bec21895-fb9e-4b69-b935-10dc864e79f5";
        assert_eq!(supplier_factor_bps(id), supplier_factor_bps(id));
        let factor = supplier_factor_bps(id);
        assert!((9_400..10_300).contains(&factor));
        let unit = effective_unit_cents(45, factor);
        assert!((42..=47).contains(&unit));
    }

    #[test]
    fn refund_uses_the_quote_unit_price() {
        assert_eq!(refund_amount_cents(RETURN_UNITS, 45), 22_500);
        assert_eq!(refund_amount_cents(1, 1), 1);
    }

    #[test]
    fn money_formats_cents() {
        assert_eq!(money(0), "$0.00");
        assert_eq!(money(1), "$0.01");
        assert_eq!(money(1_000_000), "$10000.00");
        assert_eq!(money(22_500), "$225.00");
    }
}
