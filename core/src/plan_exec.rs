//! Decisions of the plan executor that must be provable (ELYSIUM-503).
//!
//! * A step is retried only when its command provably never reached Home
//!   Assistant (`ha_unavailable`: the connection or authentication failed
//!   before `call_service` was sent). A refused or uncertain command is never
//!   sent again: a refusal would repeat, and an uncertain one may already
//!   have acted.
//! * An earlier step is undone only with fresh proof that the device still
//!   holds exactly the state this run set, that nobody commanded it since, and
//!   that the state before the step is known and different. Anything less is
//!   `unknown` with an incident, never a guess.

use crate::ledger::{Snapshot, Status};

/// Extra attempts after the first, for a command that never left Genesis.
pub const RETRY_LIMIT: u32 = 2;

/// Whether a settled command may be sent again as a new command.
pub fn retry_safe(snapshot: &Snapshot) -> bool {
    snapshot.status == Status::Failed && snapshot.reason.as_deref() == Some("ha_unavailable")
}

/// What to do with one completed step when a later step failed and asked
/// for compensation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Compensation {
    /// Send this value to restore the state before the step.
    Undo(bool),
    /// The step changed nothing (the device already had that state).
    NotNeeded,
    /// No proof that an undo is safe; the run ends `unknown` with an incident.
    Unsafe(&'static str),
}

/// The entity state read from Home Assistant right before an undo, not the
/// inventory's last event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Readback {
    /// `None` for `unavailable`, `unknown` or any non-boolean state.
    pub power: Option<bool>,
    /// HA context of the change that produced the current state.
    pub context_id: Option<String>,
}

/// What is known about one completed step when deciding its undo.
pub struct CompletedStep<'a> {
    /// The value the step set and HA confirmed.
    pub value: bool,
    /// The device state observed just before the step's command, if known.
    pub prior: Option<bool>,
    /// HA context that confirmed the step (the ledger evidence reference).
    pub confirmed_context: Option<&'a str>,
    /// Whether another Genesis command to this device was accepted after the
    /// step's and did not provably fail.
    pub newer_command: bool,
}

/// The current HA state still carries the context of the step's own change
/// only if nothing (Genesis, an app, a wall switch, an HA automation) changed
/// the entity since; any later change has a new context, even one that set
/// the same value again. An attribute-only update also gets a new context,
/// which makes the undo unsafe: a false alarm, never a wrong undo.
pub fn compensation(step: &CompletedStep<'_>, readback: Option<&Readback>) -> Compensation {
    let Some(prior) = step.prior else {
        return Compensation::Unsafe("prior_state_unknown");
    };
    if prior == step.value {
        return Compensation::NotNeeded;
    }
    if step.newer_command {
        return Compensation::Unsafe("newer_action");
    }
    let Some(readback) = readback else {
        return Compensation::Unsafe("no_fresh_state");
    };
    if readback.power != Some(step.value) {
        return Compensation::Unsafe("state_changed");
    }
    match (step.confirmed_context, readback.context_id.as_deref()) {
        (Some(ours), Some(current)) if ours == current => Compensation::Undo(prior),
        _ => Compensation::Unsafe("foreign_change"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{Actor, ActorType, CommandRequest};
    use serde_json::Value;

    fn snapshot(status: Status, reason: Option<&str>) -> Snapshot {
        Snapshot {
            request: CommandRequest {
                household_id: "home".into(),
                command_id: "cmd:one".into(),
                device_id: "ha:light.a".into(),
                capability_id: "power".into(),
                value: Value::Bool(true),
                actor: Actor {
                    actor_type: ActorType::User,
                    actor_id: "owner".into(),
                },
                idempotency_key: "k".into(),
                correlation_id: "run:one".into(),
            },
            status,
            confirmation_level: "none".into(),
            status_changed_at: "2026-12-06T10:00:00Z".into(),
            reason: reason.map(str::to_owned),
            evidence: None,
        }
    }

    fn readback(power: Option<bool>, context: &str) -> Readback {
        Readback {
            power,
            context_id: Some(context.into()),
        }
    }

    #[test]
    fn only_a_command_that_never_left_genesis_is_retried() {
        assert!(retry_safe(&snapshot(
            Status::Failed,
            Some("ha_unavailable")
        )));
        assert!(!retry_safe(&snapshot(
            Status::Failed,
            Some("provider_rejected")
        )));
        assert!(!retry_safe(&snapshot(
            Status::Unknown,
            Some("result_unverified")
        )));
        assert!(!retry_safe(&snapshot(Status::DeviceConfirmed, None)));
    }

    fn step(prior: Option<bool>, newer_command: bool) -> CompletedStep<'static> {
        CompletedStep {
            value: true,
            prior,
            confirmed_context: Some("ctx-step"),
            newer_command,
        }
    }

    #[test]
    fn undo_needs_known_prior_state_and_the_steps_own_change() {
        let ours = readback(Some(true), "ctx-step");
        assert_eq!(
            compensation(&step(Some(false), false), Some(&ours)),
            Compensation::Undo(false)
        );
        assert_eq!(
            compensation(&step(Some(true), false), Some(&ours)),
            Compensation::NotNeeded
        );
        assert_eq!(
            compensation(&step(None, false), Some(&ours)),
            Compensation::Unsafe("prior_state_unknown")
        );
        assert_eq!(
            compensation(&step(Some(false), true), Some(&ours)),
            Compensation::Unsafe("newer_action")
        );
    }

    #[test]
    fn a_foreign_changed_or_missing_state_is_never_undone() {
        // Someone switched it off and on again: same value, other context.
        assert_eq!(
            compensation(
                &step(Some(false), false),
                Some(&readback(Some(true), "ctx-wall-switch"))
            ),
            Compensation::Unsafe("foreign_change")
        );
        assert_eq!(
            compensation(
                &step(Some(false), false),
                Some(&readback(Some(false), "ctx-step"))
            ),
            Compensation::Unsafe("state_changed")
        );
        assert_eq!(
            compensation(&step(Some(false), false), Some(&readback(None, "ctx-step"))),
            Compensation::Unsafe("state_changed")
        );
        assert_eq!(
            compensation(&step(Some(false), false), None),
            Compensation::Unsafe("no_fresh_state")
        );
        let unconfirmed = CompletedStep {
            confirmed_context: None,
            ..step(Some(false), false)
        };
        assert_eq!(
            compensation(&unconfirmed, Some(&readback(Some(true), "ctx-step"))),
            Compensation::Unsafe("foreign_change")
        );
    }
}
