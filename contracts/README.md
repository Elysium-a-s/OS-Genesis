# Genesis contracts

This directory defines the first versioned wire contract shared by Genesis core, the Home Assistant adapter, the Flutter panel, and later Elysium integration. The schema defines individual messages. Genesis core exposes every message kind over authenticated HTTP:

| Route | Returns |
| --- | --- |
| `GET /v1/contracts/1.0/household` | one `household` message. Name and time zone come from the Home Assistant configuration; until HA has sent both, the route answers 503 instead of inventing them. |
| `GET /v1/contracts/1.0/devices` | array of `device` messages |
| `GET /v1/contracts/1.0/capabilities` | array of `capability` messages |
| `GET /v1/contracts/1.0/observations` | array of `observation` messages, one per capability in the inventory. `fresh` means online with a value, `stale` a known value of a device that is not online, `unknown` no value (`null`). Timestamps are normalized to UTC with `Z`. `correlation_id` is derived from device, capability, time and value, so the same observation keeps the same ID. |
| `GET /v1/contracts/1.0/commands?limit=` | array of `command` messages, newest first. `requested_at` is the first ledger event; the append-only history stays in `GET /v1/commands/{id}`. |

Every route emits only schema-defined fields. A value the schema would reject (an identifier outside the pattern, an unparseable time) is answered with 502 rather than sent half-valid.

## Version 1.0

- Schema: [v1/message.schema.json](v1/message.schema.json) (JSON Schema Draft 2020-12).
- Valid examples: [v1/examples/](v1/examples/).
- Validation: `python3 -m pip install -r contracts/requirements-dev.txt` then `python3 -m unittest discover -s contracts/tests -v` from the repository root.

The root schema accepts five message kinds: `household`, `device`, `capability`, `observation`, and `command`. Every message has `schema_version: "1.0"` and a `kind`. Unknown fields are rejected. Identifiers are opaque strings; clients must not parse provider or ownership information out of them.

## Identity and ownership

- `household_id` scopes each device, capability, observation, and command. Authorization must verify that the actor can access this household; schema validation alone cannot do that.
- `device_id` and `capability_id` are Genesis identities. Provider references stay separate and must not become the primary identity.
- A capability states its read/write support and primitive value type. The first pilot uses a boolean `switch` capability for a light. The runtime must check a command value against the referenced capability; JSON Schema cannot validate a cross-message relationship.
- `actor` is required on commands. The runtime resolves the actor against authentication and household membership. A caller-supplied actor field is not proof of identity.

## Observations and commands

- `observation` stores a reported value, source, observed/received timestamps, quality, and correlation ID. `unknown` quality carries `null` value. Timestamps use UTC RFC 3339 form ending in `Z`; the validator checks the date-time format.
- `command` carries a stable `command_id`, `idempotency_key`, `correlation_id`, actor, requested value, current status, confirmation level, and timestamps. Repeated requests with the same household + idempotency key must return the same logical command result rather than perform a second physical action. The service owns this guarantee.
- `accepted` znamená, že Genesis uložil zámer a idempotency key. Neznamená odoslanie ani vykonanie. `sent` znamená iba pokus odoslať príkaz.
- `provider_confirmed` requires provider acknowledgment evidence. It means the Home Assistant or other provider accepted the command, **not** that the physical device changed state.
- `device_confirmed` requires a correlated device observation. The service must verify that the observation is fresh, belongs to the same device/capability, and matches the requested value before emitting this status.
- `unknown` is an explicit outcome when the actual effect cannot be established. It cannot claim device confirmation. A timeout, failure, or rejection requires a reason.
- The command object is a snapshot. The execution ledger in `core/src/ledger.rs` retains each status change as an append-only event with its own timestamp, actor, and correlation ID; overwriting this object is not an audit log.

## Evolution

Version `1.0` is intentionally narrow. A breaking field or semantic change requires a new versioned schema directory and migration plan. Additive changes within v1 require a reviewed schema change, examples, and tests; existing clients must not silently accept unknown fields. The `accepted` enum value was added for ELYSIUM-335; consumers of v1 must handle it as a non-confirmed state. Persisted events must retain their original schema version.

The Elysium Behavior decision payload is specified separately in [behavior/](behavior/README.md) for ELYSIUM-342. It does not grant access by itself; Genesis must authenticate the service and enforce household authorization before execution.

The proposed scene and automation definition is specified separately in [rules/](rules/README.md) for ELYSIUM-464. It does not execute or authorize commands.
