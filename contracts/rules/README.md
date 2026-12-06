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
`unknown` and cannot be retried under the same run ID. The executor accepts
boolean `power` steps with `on_failure: stop` or `compensate`; `notify` is
still refused because there is no delivery channel.

ELYSIUM-503 adds the safe parts. A step is retried as a new command (at most
twice) only when its command provably never reached Home Assistant.
`compensate` undoes earlier confirmed steps only with a fresh HA readback
whose context is still the step's own confirmation, a known and different
prior state, and no later Genesis command to the device. Anything less ends
the run `unknown` with an incident. An owner approves one exact revision of a
plan with an `at` or `device_state` trigger via `POST /v1/plans/approve`.
Each fire then runs that stored revision once under a deterministic run ID,
or is recorded as skipped with a reason.

ELYSIUM-458 adds `POST /v1/plans/preview`. It shows a manual plan's steps in run order, with:
- current and target state, and whether each step changes anything;
- whether the caller may run each step;
- warnings: the same device twice, active timed access, open incidents, or an approved rule that reverses a step;
- the expected outcome.

It sends nothing. A step with `requires_confirmation` or on a sensitive device runs only with a confirmation from that preview. The confirmation is single use, lasts two minutes, and is bound to the caller and to the exact plan document.

`revision` changes when a plan is edited. The runtime persists the exact
revision for each run and each approval. Physical device checks still need
pilot work on the HA Green. Simulation belongs to ELYSIUM-467.

Validate from the repository root with
`python3 -m unittest discover -s contracts/tests -v` after installing
`contracts/requirements-dev.txt`.
