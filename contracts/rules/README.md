# Genesis rule plan contract

`v1/plan.schema.json` describes a proposed scene or automation. It is separate
from the existing device/command v1 wire schema: no current client is required
to accept a new message kind. The two examples show a manual light command and
a two-step movie scene. `contracts/rules/validate.py` is a reference validator
for contract tests, not the live Rust executor.

A plan is **not authorization or proof of execution**. Before activation, the
runtime must resolve the authenticated actor and household, current device and
capability inventory, current role, confirmation policy, dependency graph and
value bounds. It must reject stale or foreign references. A step requiring
confirmation cannot be executed from this document alone. Each execution must
create its own idempotency key and correlation ID and use the existing ledger;
the plan definition does not carry a reusable execution key. A failed step
stops dependent steps. `compensate` means a request to consider a safe inverse,
not permission to blindly repeat a physical action.

`core/src/rule_plan.rs` parses the v1 document and checks manual plans against
the live HA power inventory, caller, role, conditions, confirmation policy and
dependency order. `POST /v1/plans/run` accepts `{ "run_id": "run:...", "plan": {...} }`
from a controlling member or owner and sends ordered steps through the existing
HA command path. `GET /v1/plans/runs/{run_id}` returns the durable receipt. A
run stops unless a step reaches `device_confirmed`; an uncertain result remains
`unknown` and cannot be retried under the same run ID. The current executor
accepts only manual triggers, boolean `power` steps and `on_failure: stop`.
Automated trigger consumption, notifications and compensation remain disabled.

`revision` changes when a plan is edited. The runtime persists the exact
revision for each run. Trigger evaluation and scheduling are separate from
execution; compensation and physical device checks still need ELYSIUM-466
pilot work. Simulation belongs to ELYSIUM-467.

Validate from the repository root with
`python3 -m unittest discover -s contracts/tests -v` after installing
`contracts/requirements-dev.txt`.
