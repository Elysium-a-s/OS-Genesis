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

`core/src/rule_plan.rs` now parses the v1 document and checks manual plans
against the live HA power inventory, caller, role, conditions, confirmation
policy and dependency order. This is a prerequisite for ELYSIUM-466, not an
exposed execution endpoint; no plan action is sent yet.

`revision` changes when a plan is edited. A future executor should persist the
exact revision used for each run. Trigger evaluation, scheduling, retries,
compensation and physical device checks belong to later implementation stories
ELYSIUM-465/466. Simulation belongs to ELYSIUM-467. No endpoint or automation
is enabled by this contract alone.

Validate from the repository root with
`python3 -m unittest discover -s contracts/tests -v` after installing
`contracts/requirements-dev.txt`.
