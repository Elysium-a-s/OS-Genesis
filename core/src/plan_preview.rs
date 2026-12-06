//! What a manual plan would do, before anything is sent (ELYSIUM-458).
//!
//! The preview shows every step in run order with the device's current
//! state, the target, whether the step changes anything, whether the caller
//! may run it, and what could get in its way: the same device set twice,
//! a timed access from Elysium Behavior holding the device, an open incident,
//! or an approved rule that will set the device differently later. A plan
//! with a sensitive device or a step marked `requires_confirmation` runs only
//! with a confirmation issued by this preview: one use, two minutes, bound to
//! the caller and to the exact plan document.

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::params;
use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    ha::{Availability, Device},
    identity::Role,
    ledger::{Ledger, LedgerError},
    rule_plan::{role_permits, Plan, Rejection},
    rule_trigger::Trigger,
};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS plan_confirmations (
    confirmation_id TEXT PRIMARY KEY,
    household_id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    plan_digest TEXT NOT NULL,
    issued_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    used_at TEXT
  );";

/// How long a confirmation from a preview stays usable.
pub const CONFIRMATION_TTL_SECONDS: i64 = 120;
/// How far ahead approved time rules are compared with a plan.
const RULE_HORIZON_HOURS: i64 = 24;

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The identity of the exact plan document a confirmation is for.
pub fn digest(plan: &Plan) -> Result<String, LedgerError> {
    let bytes = serde_json::to_vec(plan)?;
    Ok(Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[derive(Clone, Debug, Serialize)]
pub struct Confirmation {
    pub confirmation_id: String,
    pub expires_at: String,
}

pub fn issue_confirmation(
    ledger: &Ledger,
    household_id: &str,
    actor_id: &str,
    plan_digest: &str,
    now: DateTime<Utc>,
) -> Result<Confirmation, LedgerError> {
    let confirmation = Confirmation {
        confirmation_id: format!("planconf:{}", Uuid::new_v4()),
        expires_at: stamp(now + Duration::seconds(CONFIRMATION_TTL_SECONDS)),
    };
    ledger.connection().execute(
        "INSERT INTO plan_confirmations
           (confirmation_id, household_id, actor_id, plan_digest, issued_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            &confirmation.confirmation_id,
            household_id,
            actor_id,
            plan_digest,
            stamp(now),
            &confirmation.expires_at
        ],
    )?;
    Ok(confirmation)
}

/// Uses a confirmation once. It must be the caller's own, unexpired, unused
/// and for exactly this plan document; anything else returns `false`.
pub fn consume_confirmation(
    ledger: &Ledger,
    household_id: &str,
    actor_id: &str,
    confirmation_id: &str,
    plan_digest: &str,
    now: DateTime<Utc>,
) -> Result<bool, LedgerError> {
    Ok(ledger.connection().execute(
        "UPDATE plan_confirmations SET used_at = ?6
         WHERE confirmation_id = ?1 AND household_id = ?2 AND actor_id = ?3
           AND plan_digest = ?4 AND used_at IS NULL AND expires_at > ?5",
        params![
            confirmation_id,
            household_id,
            actor_id,
            plan_digest,
            stamp(now),
            stamp(now)
        ],
    )? == 1)
}

/// What the caller knows about one step's device.
#[derive(Clone, Debug, Default)]
pub struct StepContext {
    /// The live device the step resolves to, if any.
    pub device: Option<Device>,
    pub sensitive: bool,
    /// An open timed access (Elysium Behavior) on the device.
    pub open_grant: Option<String>,
    pub open_incidents: Vec<String>,
    /// Approved time rules that set this device to the other value later:
    /// `(plan_id, at)`.
    pub later_rules: Vec<(String, String)>,
}

#[derive(Clone, Debug, Serialize)]
pub struct StepPreview {
    pub step_id: String,
    pub device_id: String,
    pub name: Option<String>,
    pub current: Option<bool>,
    pub target: Option<bool>,
    /// `change`, `no_change` (already in the target state) or `unknown_state`.
    pub effect: &'static str,
    pub depends_on: Vec<String>,
    pub required_role: Role,
    pub allowed: bool,
    pub sensitive: bool,
    pub needs_confirmation: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Warning {
    /// `same_device_twice`, `timed_access_active`, `open_incident` or `later_rule`.
    pub kind: &'static str,
    pub step_ids: Vec<String>,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Preview {
    /// `ready`, `needs_confirmation` or `blocked`.
    pub verdict: &'static str,
    /// Why the plan is blocked (a validation code).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// Step IDs in the order they would run; empty when blocked.
    pub order: Vec<String>,
    pub steps: Vec<StepPreview>,
    pub warnings: Vec<Warning>,
    /// The expected outcome in one sentence.
    pub summary: String,
    pub plan_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<Confirmation>,
}

fn same_device(left: &StepContext, right: &StepContext, left_id: &str, right_id: &str) -> bool {
    match (&left.device, &right.device) {
        (Some(a), Some(b)) => a.provider_device_ref == b.provider_device_ref,
        _ => left_id == right_id,
    }
}

/// The preview of `plan` for a caller with `role`. `validation` is the result
/// of `rule_plan::validate_confirmed`; `contexts` is one entry per step.
pub fn build(
    plan: &Plan,
    role: Role,
    validation: Result<Vec<usize>, Rejection>,
    contexts: &[StepContext],
) -> Result<Preview, LedgerError> {
    let mut steps = Vec::with_capacity(plan.steps.len());
    let mut warnings = Vec::new();
    for (index, step) in plan.steps.iter().enumerate() {
        let context = contexts.get(index).cloned().unwrap_or_default();
        let target = step.value.as_bool();
        let current = context
            .device
            .as_ref()
            .filter(|device| device.availability == Availability::Online)
            .and_then(|device| device.power);
        let effect = match (current, target) {
            (Some(current), Some(target)) if current == target => "no_change",
            (Some(_), Some(_)) => "change",
            _ => "unknown_state",
        };
        if let Some(decision_id) = &context.open_grant {
            warnings.push(Warning {
                kind: "timed_access_active",
                step_ids: vec![step.step_id.clone()],
                detail: format!(
                    "A timed access from Elysium Behavior ({decision_id}) holds {}; changing it now works against that access.",
                    step.device_id
                ),
            });
        }
        if !context.open_incidents.is_empty() {
            warnings.push(Warning {
                kind: "open_incident",
                step_ids: vec![step.step_id.clone()],
                detail: format!(
                    "{} has an open incident ({}); its state may not be what Genesis last saw.",
                    step.device_id,
                    context.open_incidents.join(", ")
                ),
            });
        }
        for (plan_id, at) in &context.later_rules {
            warnings.push(Warning {
                kind: "later_rule",
                step_ids: vec![step.step_id.clone()],
                detail: format!(
                    "The approved rule {plan_id} sets {} the other way at {at}.",
                    step.device_id
                ),
            });
        }
        steps.push(StepPreview {
            step_id: step.step_id.clone(),
            device_id: step.device_id.clone(),
            name: context.device.as_ref().map(|device| device.name.clone()),
            current,
            target,
            effect,
            depends_on: step.depends_on.clone(),
            required_role: step.required_role,
            allowed: role_permits(role, step.required_role),
            sensitive: context.sensitive,
            needs_confirmation: context.sensitive || step.requires_confirmation,
        });
    }
    for (i, left) in plan.steps.iter().enumerate() {
        for (j, right) in plan.steps.iter().enumerate().skip(i + 1) {
            let (Some(a), Some(b)) = (contexts.get(i), contexts.get(j)) else {
                continue;
            };
            if same_device(a, b, &left.device_id, &right.device_id) {
                warnings.push(Warning {
                    kind: "same_device_twice",
                    step_ids: vec![left.step_id.clone(), right.step_id.clone()],
                    detail: if left.value == right.value {
                        format!("Both steps set {} to the same value.", left.device_id)
                    } else {
                        format!(
                            "The steps set {} to opposite values; the later step in the run order wins.",
                            left.device_id
                        )
                    },
                });
            }
        }
    }

    let (verdict, reason, order) = match &validation {
        Err(rejection) => ("blocked", Some(rejection.code()), Vec::new()),
        Ok(order) => (
            if steps.iter().any(|step| step.needs_confirmation) {
                "needs_confirmation"
            } else {
                "ready"
            },
            None,
            order
                .iter()
                .map(|&index| plan.steps[index].step_id.clone())
                .collect(),
        ),
    };
    let changes = steps.iter().filter(|step| step.effect == "change").count();
    let unchanged = steps
        .iter()
        .filter(|step| step.effect == "no_change")
        .count();
    let summary = match verdict {
        "blocked" => format!(
            "This plan cannot run ({}). Nothing is sent.",
            reason.unwrap_or("contract")
        ),
        _ => {
            let mut text = format!(
                "{} step(s): {changes} would change a device, {unchanged} already in the target state. Nothing is sent until you run it; each step counts as done only when the device confirms it.",
                steps.len()
            );
            if verdict == "needs_confirmation" {
                text.push_str(" A sensitive step needs your confirmation.");
            }
            text
        }
    };
    Ok(Preview {
        verdict,
        reason,
        order,
        steps,
        warnings,
        summary,
        plan_digest: digest(plan)?,
        confirmation: None,
    })
}

/// Open timed access (Elysium Behavior) on any of `device_ids`.
pub fn open_grant(
    ledger: &Ledger,
    household_id: &str,
    device_ids: &[String],
) -> Result<Option<String>, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT decision_id, device_id FROM access_grants
         WHERE household_id = ?1 AND state IN ('granted', 'active', 'relock_pending')
         ORDER BY expires_at",
    )?;
    let rows = statement
        .query_map([household_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .find(|(_, device_id)| device_ids.contains(device_id))
        .map(|(decision_id, _)| decision_id))
}

/// Open incidents that concern any of `device_ids`: timed-access incidents on
/// the device and plan-run incidents of runs with a step on it.
pub fn open_incidents(
    ledger: &Ledger,
    household_id: &str,
    device_ids: &[String],
) -> Result<Vec<String>, LedgerError> {
    let mut found = Vec::new();
    let mut statement = ledger.connection().prepare(
        "SELECT i.incident_id, g.device_id FROM incidents i
         JOIN access_grants g ON g.decision_id = i.decision_id
         WHERE g.household_id = ?1 AND i.resolved_at IS NULL",
    )?;
    for row in statement.query_map([household_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (incident_id, device_id) = row?;
        if device_ids.contains(&device_id) {
            found.push(incident_id);
        }
    }
    let mut statement = ledger.connection().prepare(
        "SELECT i.incident_id, r.plan_json FROM plan_run_incidents i
         JOIN plan_runs r ON r.run_id = i.run_id
         WHERE i.household_id = ?1 AND i.resolved_at IS NULL",
    )?;
    for row in statement.query_map([household_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (incident_id, plan_json) = row?;
        let touches = serde_json::from_str::<Plan>(&plan_json)
            .map(|plan| {
                plan.steps
                    .iter()
                    .any(|step| device_ids.contains(&step.device_id))
            })
            .unwrap_or(false);
        if touches {
            found.push(incident_id);
        }
    }
    Ok(found)
}

/// Approved time rules due within the next day that set any of `device_ids`
/// to the opposite of `value`.
pub fn later_rules(
    ledger: &Ledger,
    household_id: &str,
    device_ids: &[String],
    value: bool,
    now: DateTime<Utc>,
) -> Result<Vec<(String, String)>, LedgerError> {
    let mut found = Vec::new();
    for rule in crate::rule_trigger::active_rules(ledger, household_id)? {
        let Trigger::At { at } = &rule.trigger else {
            continue;
        };
        let Ok(when) = DateTime::parse_from_rfc3339(at) else {
            continue;
        };
        let when = when.with_timezone(&Utc);
        if when <= now || when > now + Duration::hours(RULE_HORIZON_HOURS) {
            continue;
        }
        let Some((plan, _)) =
            crate::plan_run::approved(ledger, household_id, &rule.plan_id, rule.revision)?
        else {
            continue;
        };
        if plan.steps.iter().any(|step| {
            device_ids.contains(&step.device_id) && step.value.as_bool() == Some(!value)
        }) {
            found.push((rule.plan_id.clone(), at.clone()));
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ha::StateSource;

    fn device(id: &str, power: Option<bool>) -> Device {
        Device {
            device_id: id.into(),
            provider: "home_assistant",
            provider_device_ref: id.trim_start_matches("ha:").into(),
            name: id.trim_start_matches("ha:light.").into(),
            capability_id: "power",
            capability_type: "switch",
            writable: true,
            power,
            observed_at: None,
            received_at: "2026-12-06T10:00:00Z".into(),
            state_source: StateSource::HaSnapshot,
            availability: Availability::Online,
        }
    }

    fn scene() -> Plan {
        serde_json::from_value(serde_json::json!({
            "schema_version":"1.0", "kind":"rule_plan", "household_id":"home",
            "plan_id":"plan:sleep", "revision":1,
            "actor":{"actor_type":"user","actor_id":"pilot-owner"},
            "trigger":{"type":"manual"}, "conditions":[],
            "steps":[
                {"step_id":"step:hall","device_id":"ha:light.hall","capability_id":"power",
                 "operation":"set","value":false,"depends_on":[],"required_role":"member",
                 "requires_confirmation":false,"on_failure":"stop"},
                {"step_id":"step:boiler","device_id":"ha:switch.boiler","capability_id":"power",
                 "operation":"set","value":false,"depends_on":["step:hall"],"required_role":"owner",
                 "requires_confirmation":false,"on_failure":"stop"}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn a_scene_shows_effects_permissions_and_order() {
        let plan = scene();
        let contexts = [
            StepContext {
                device: Some(device("ha:light.hall", Some(true))),
                ..StepContext::default()
            },
            StepContext {
                device: Some(device("ha:switch.boiler", Some(false))),
                ..StepContext::default()
            },
        ];
        let preview = build(&plan, Role::Owner, Ok(vec![0, 1]), &contexts).unwrap();
        assert_eq!(preview.verdict, "ready");
        assert_eq!(preview.order, ["step:hall", "step:boiler"]);
        assert_eq!(preview.steps[0].effect, "change");
        assert_eq!(preview.steps[1].effect, "no_change");
        assert!(preview.steps.iter().all(|step| step.allowed));
        assert!(preview
            .summary
            .starts_with("2 step(s): 1 would change a device, 1 already"));
        assert!(preview.confirmation.is_none());

        let member = build(&plan, Role::Member, Err(Rejection::Role), &contexts).unwrap();
        assert_eq!(member.verdict, "blocked");
        assert_eq!(member.reason, Some("role"));
        assert!(member.order.is_empty());
        assert!(member.steps[0].allowed);
        assert!(!member.steps[1].allowed);
        assert!(member.summary.contains("Nothing is sent"));
    }

    #[test]
    fn a_sensitive_step_needs_confirmation_and_conflicts_are_listed() {
        let mut plan = scene();
        plan.steps[1].device_id = "ha:light.hall".into();
        plan.steps[1].value = serde_json::Value::Bool(true);
        let contexts = [
            StepContext {
                device: Some(device("ha:light.hall", Some(true))),
                open_grant: Some("decision:7".into()),
                open_incidents: vec!["plan_run_uncertain:run:1".into()],
                later_rules: vec![("plan:night".into(), "2026-12-06T22:00:00Z".into())],
                ..StepContext::default()
            },
            StepContext {
                device: Some(device("ha:light.hall", Some(true))),
                sensitive: true,
                ..StepContext::default()
            },
        ];
        let preview = build(&plan, Role::Owner, Ok(vec![0, 1]), &contexts).unwrap();
        assert_eq!(preview.verdict, "needs_confirmation");
        assert!(preview.steps[1].needs_confirmation);
        let kinds: Vec<_> = preview
            .warnings
            .iter()
            .map(|warning| warning.kind)
            .collect();
        assert_eq!(
            kinds,
            [
                "timed_access_active",
                "open_incident",
                "later_rule",
                "same_device_twice"
            ]
        );
        assert!(preview.warnings[3].detail.contains("opposite values"));
        assert!(preview.summary.ends_with("needs your confirmation."));
    }

    #[test]
    fn a_confirmation_is_single_use_bound_to_caller_plan_and_time() {
        let ledger = Ledger::open(":memory:").unwrap();
        let plan = scene();
        let digest = digest(&plan).unwrap();
        let now = Utc::now();
        let issued = issue_confirmation(&ledger, "home", "pilot-owner", &digest, now).unwrap();
        let id = issued.confirmation_id.as_str();
        // Someone else, another plan document, or too late: refused.
        assert!(!consume_confirmation(&ledger, "home", "user:bob", id, &digest, now).unwrap());
        assert!(!consume_confirmation(&ledger, "home", "pilot-owner", id, "other", now).unwrap());
        let late = now + Duration::seconds(CONFIRMATION_TTL_SECONDS + 1);
        assert!(!consume_confirmation(&ledger, "home", "pilot-owner", id, &digest, late).unwrap());
        assert!(consume_confirmation(&ledger, "home", "pilot-owner", id, &digest, now).unwrap());
        assert!(!consume_confirmation(&ledger, "home", "pilot-owner", id, &digest, now).unwrap());
        let mut edited = plan.clone();
        edited.steps[0].value = serde_json::Value::Bool(true);
        assert_ne!(super::digest(&edited).unwrap(), digest);
    }
}
