#!/usr/bin/env python3
"""Minimal, stdlib-only mock for the Phase 4 enrichment gateway contract.

It demonstrates job idempotency, stage retries, partial results, cost/margin,
and redaction without live provider credentials or runtime wiring.

Run: python3 scripts/enrichment_mock.py
"""

from __future__ import annotations

import hashlib
import json
import copy
from dataclasses import dataclass
from typing import Any, Callable

PRICE_MICRO = 750_000  # $0.75 per job
MAX_ATTEMPTS = 3
SENSITIVE_KEYS = {"api_key", "authorization", "secret", "password", "token"}


class ProviderError(Exception):
    def __init__(self, code: str, retryable: bool):
        super().__init__(code)
        self.code = code
        self.retryable = retryable


class BudgetExceeded(Exception):
    pass


@dataclass
class LedgerEntry:
    job_id: str
    stage: str
    provider: str
    endpoint: str
    call_id: str
    idempotency_key: str
    attempt: int
    estimate_micro_usd: int
    actual_micro_usd: int
    replayed: bool
    status: str
    error: str = ""


JOBS: dict[str, dict[str, Any]] = {}
LEDGER: list[LedgerEntry] = []
PROVIDER_CACHE: dict[str, tuple[dict[str, Any], int, bool]] = {}
VERIFY_ATTEMPTS: dict[str, int] = {}
TRANSIENT_VERIFY: set[str] = set()


def h(*parts: str) -> str:
    return hashlib.sha256(":".join(parts).encode()).hexdigest()[:24]


def redact(value: Any) -> Any:
    if isinstance(value, dict):
        return {
            key: ("[REDACTED]" if key.lower() in SENSITIVE_KEYS else redact(item))
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [redact(item) for item in value]
    return value


def company_enrich(target: dict[str, Any], key: str) -> tuple[dict[str, Any], int, bool]:
    if key in PROVIDER_CACHE:
        data, cost, _ = PROVIDER_CACHE[key]
        return data, 0, True
    data = {
        "name": target["name"],
        "domain": target.get("domain"),
        "linkedin_url": target.get("linkedin_url"),
        "industry": "Industrial",
        "employee_count": "120",
        # Deliberately secret-bearing to test the redaction boundary.
        "api_key": "sk-live-mock-secret",
        "authorization": "Bearer mock-token",
    }
    cost = 120_000
    PROVIDER_CACHE[key] = (data, cost, False)
    return data, cost, False


def employee_finder(target: dict[str, Any], key: str) -> tuple[dict[str, Any], int, bool]:
    if key in PROVIDER_CACHE:
        data, cost, _ = PROVIDER_CACHE[key]
        return data, 0, True
    if target["name"] == "Gamma":
        raise ProviderError("quota_exceeded", retryable=False)
    people = [
        {"name": "Ada Lovelace", "title": "Buyer", "email": None, "linkedin_url": None},
        {"name": "Grace Hopper", "title": "Purchasing", "email": None, "linkedin_url": None},
    ]
    data = {"people": people}
    cost = 80_000
    PROVIDER_CACHE[key] = (data, cost, False)
    return data, cost, False


def email_find(person: dict[str, Any], key: str) -> tuple[dict[str, Any], int, bool]:
    if key in PROVIDER_CACHE:
        data, cost, _ = PROVIDER_CACHE[key]
        return data, 0, True
    email = person.get("email") or (
        person["name"].lower().replace(" ", ".") + "@example.com"
    )
    data = {"email": email}
    cost = 40_000
    PROVIDER_CACHE[key] = (data, cost, False)
    return data, cost, False


def email_verify(email: str, key: str) -> tuple[dict[str, Any], int, bool]:
    if key in PROVIDER_CACHE:
        data, cost, _ = PROVIDER_CACHE[key]
        return data, 0, True
    VERIFY_ATTEMPTS[key] = VERIFY_ATTEMPTS.get(key, 0) + 1
    if VERIFY_ATTEMPTS[key] == 1 and email in TRANSIENT_VERIFY:
        raise ProviderError("transient_provider_error", retryable=True)
    data = {"status": "verified", "deliverable": True}
    cost = 25_000
    PROVIDER_CACHE[key] = (data, cost, False)
    return data, cost, False


def call_provider(
    *,
    job_id: str,
    stage: str,
    provider: str,
    endpoint: str,
    key: str,
    estimate: int,
    fn: Callable[[str], tuple[dict[str, Any], int, bool]],
) -> tuple[dict[str, Any], int]:
    last: ProviderError | None = None
    for attempt in range(1, MAX_ATTEMPTS + 1):
        try:
            data, cost, replayed = fn(key)
            LEDGER.append(
                LedgerEntry(
                    job_id=job_id,
                    stage=stage,
                    provider=provider,
                    endpoint=endpoint,
                    call_id=h(job_id, stage, key, str(attempt)),
                    idempotency_key=key,
                    attempt=attempt,
                    estimate_micro_usd=estimate,
                    actual_micro_usd=cost,
                    replayed=replayed,
                    status="replayed" if replayed else "charged",
                )
            )
            return data, cost
        except ProviderError as error:
            last = error
            LEDGER.append(
                LedgerEntry(
                    job_id=job_id,
                    stage=stage,
                    provider=provider,
                    endpoint=endpoint,
                    call_id=h(job_id, stage, key, str(attempt)),
                    idempotency_key=key,
                    attempt=attempt,
                    estimate_micro_usd=estimate,
                    actual_micro_usd=0,
                    replayed=False,
                    status="failed_attempt",
                    error=error.code,
                )
            )
            if not error.retryable or attempt == MAX_ATTEMPTS:
                raise
    raise last or ProviderError("unknown", retryable=False)


def job_cost(job_id: str) -> int:
    return sum(
        entry.actual_micro_usd
        for entry in LEDGER
        if entry.job_id == job_id and entry.status in {"charged", "replayed"}
    )


def run_job(request: dict[str, Any]) -> dict[str, Any]:
    job_key = request["idempotency_key"]
    if job_key in JOBS:
        original = JOBS[job_key]
        replay = copy.deepcopy(original)
        replay["replayed"] = True
        replay["cost_micro"] = 0
        replay["charged_cost_micro"] = original["ledger_cost_micro"]
        return replay

    job_id = h("job", job_key)
    target = request["target"]
    stages = request["stages"]
    budget = int(request.get("budget_usd", 0.50) * 1_000_000)
    completed: list[str] = []
    profile: dict[str, Any] | None = None
    people: list[dict[str, Any]] = []
    error: dict[str, str] | None = None
    status = "failed"

    try:
        if "company" in stages:
            profile, _ = call_provider(
                job_id=job_id,
                stage="company",
                provider="treg",
                endpoint="treg.companies.enrich",
                key=f"{job_key}:company",
                estimate=150_000,
                fn=lambda key: company_enrich(target, key),
            )
            completed.append("company")

        if "people" in stages:
            data, _ = call_provider(
                job_id=job_id,
                stage="people",
                provider="blitzapi",
                endpoint="blitzapi.people.employee-finder",
                key=f"{job_key}:people",
                estimate=100_000,
                fn=lambda key: employee_finder(target, key),
            )
            people = data.get("people", [])
            completed.append("people")

        for person in people:
            if "email_find" in stages:
                data, _ = call_provider(
                    job_id=job_id,
                    stage=f"email_find:{person['name']}",
                    provider="treg",
                    endpoint="treg.people.email.find",
                    key=f"{job_key}:email_find:{person['name']}",
                    estimate=50_000,
                    fn=lambda key, p=person: email_find(p, key),
                )
                person["email"] = data.get("email")
                completed.append(f"email_find:{person['name']}")

            if "email_verify" in stages and person.get("email"):
                data, _ = call_provider(
                    job_id=job_id,
                    stage=f"email_verify:{person['email']}",
                    provider="treg",
                    endpoint="treg.people.email.verify",
                    key=f"{job_key}:email_verify:{person['email']}",
                    estimate=30_000,
                    fn=lambda key, email=person["email"]: email_verify(email, key),
                )
                person["email_status"] = data.get("status", "unknown")
                completed.append(f"email_verify:{person['email']}")

        status = "complete"
    except ProviderError as exc:
        status = "partial" if completed else "failed"
        error = {"code": exc.code, "message": exc.code}
    except BudgetExceeded:
        status = "partial" if completed else "failed"
        error = {"code": "budget_exceeded", "message": "job budget exceeded"}

    ledger_cost = job_cost(job_id)
    result = {
        "job_id": job_id,
        "idempotency_key": job_key,
        "status": status,
        "input": target,
        "company_profile": redact(profile) if profile else None,
        "decision_makers": [redact(person) for person in people],
        "stages_completed": completed,
        "error": error,
        "cost_micro": ledger_cost,
        "ledger_cost_micro": ledger_cost,
        "charged_cost_micro": ledger_cost,
        "price_micro": PRICE_MICRO,
        "margin_micro": PRICE_MICRO - ledger_cost,
        "replayed": False,
        "ledger": [entry.__dict__ for entry in LEDGER if entry.job_id == job_id],
    }
    JOBS[job_key] = result
    return copy.deepcopy(result)


def scenario(name: str, request: dict[str, Any]) -> dict[str, Any]:
    result = run_job(request)
    print(
        json.dumps(
            {
                "scenario": name,
                "job_id": result["job_id"],
                "status": result["status"],
                "cost_micro": result["cost_micro"],
                "margin_micro": result["margin_micro"],
                "stages_completed": result["stages_completed"],
                "error": result["error"],
                "replayed": result["replayed"],
            },
            sort_keys=True,
        )
    )
    return result


def main() -> None:
    baseline_request = {
        "idempotency_key": "scenario-baseline",
        "target": {"name": "Acme", "domain": "acme.com"},
        "stages": ["company", "people", "email_find", "email_verify"],
        "budget_usd": 0.50,
    }
    baseline = scenario("baseline", baseline_request)
    assert baseline["status"] == "complete"
    assert baseline["cost_micro"] > 0

    replay = scenario("idempotent_replay", baseline_request)
    assert replay["replayed"] is True
    assert replay["cost_micro"] == 0
    assert replay["ledger_cost_micro"] == baseline["ledger_cost_micro"]

    TRANSIENT_VERIFY.add("ada.lovelace@example.com")
    retry_request = {
        "idempotency_key": "scenario-retry",
        "target": {"name": "Beta", "domain": "beta.example"},
        "stages": ["company", "people", "email_find", "email_verify"],
        "budget_usd": 0.50,
    }
    retried = scenario("transient_retry", retry_request)
    assert retried["status"] == "complete"
    verify_attempts = [
        entry
        for entry in LEDGER
        if entry.job_id == retried["job_id"]
        and entry.stage.startswith("email_verify:ada.lovelace")
    ]
    assert any(entry.status == "failed_attempt" for entry in verify_attempts)
    assert any(entry.status == "charged" for entry in verify_attempts)

    partial_request = {
        "idempotency_key": "scenario-partial",
        "target": {"name": "Gamma", "domain": "gamma.example"},
        "stages": ["company", "people", "email_find", "email_verify"],
        "budget_usd": 0.50,
    }
    partial = scenario("quota_partial", partial_request)
    assert partial["status"] == "partial"
    assert "company" in partial["stages_completed"]
    assert "people" not in partial["stages_completed"]
    assert partial["error"] and partial["error"]["code"] == "quota_exceeded"

    serialized = json.dumps(baseline)
    assert "sk-live-mock-secret" not in serialized
    assert "Bearer mock-token" not in serialized

    charged = sum(
        entry.actual_micro_usd
        for entry in LEDGER
        if entry.status in {"charged", "replayed"}
    )
    replays = sum(1 for entry in LEDGER if entry.status == "replayed")
    print(
        json.dumps(
            {
                "summary": {
                    "jobs": len({entry.job_id for entry in LEDGER}),
                    "ledger_rows": len(LEDGER),
                    "charged_micro_usd": charged,
                    "replayed_rows": replays,
                    "redaction": "verified",
                }
            },
            sort_keys=True,
        )
    )
    print("PASS")


if __name__ == "__main__":
    main()