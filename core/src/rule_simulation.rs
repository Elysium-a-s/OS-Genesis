//! Read-only replay of externally attributed HA state changes against proposed
//! rules. Recording observations never creates a command or activates a plan.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::params;
use serde::Serialize;

use crate::{
    ledger::{Ledger, LedgerError},
    rule_plan::{Plan, Trigger},
};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS external_state_events (
    household_id TEXT NOT NULL,
    provider_context_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    capability_id TEXT NOT NULL,
    old_value INTEGER NOT NULL,
    new_value INTEGER NOT NULL,
    received_at TEXT NOT NULL,
    PRIMARY KEY (household_id, provider_context_id, device_id, capability_id, old_value, new_value)
  );
  CREATE INDEX IF NOT EXISTS external_state_events_recent
    ON external_state_events(household_id, received_at);";

#[derive(Clone, Debug, Serialize)]
pub struct ConflictSide {
    pub plan_id: String,
    pub actor_id: String,
    pub value: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Conflict {
    pub at: String,
    pub cause: &'static str,
    pub trigger_key: String,
    pub device_id: String,
    pub capability_id: String,
    pub sides: Vec<ConflictSide>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Simulation {
    pub historical_events: usize,
    pub proposed_actions: usize,
    pub conflicts: Vec<Conflict>,
}

#[derive(Clone, Debug)]
struct StateEvent {
    context_id: String,
    device_id: String,
    old_value: bool,
    new_value: bool,
    at: String,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

/// Store only an external, known transition. Context is the dedupe key supplied
/// by HA. Unknown or self-caused events must be filtered by the caller.
pub fn record_external(
    ledger: &Ledger,
    household_id: &str,
    context_id: &str,
    device_id: &str,
    old_value: Option<bool>,
    new_value: bool,
    at: DateTime<Utc>,
) -> Result<bool, LedgerError> {
    let Some(old_value) = old_value else {
        return Ok(false);
    };
    if old_value == new_value
        || !valid_id(household_id)
        || !valid_id(context_id)
        || !valid_id(device_id)
    {
        return Ok(false);
    }
    let changed = ledger.connection().execute(
        "INSERT OR IGNORE INTO external_state_events
         (household_id, provider_context_id, device_id, capability_id, old_value, new_value, received_at)
         VALUES (?1, ?2, ?3, 'power', ?4, ?5, ?6)",
        params![household_id, context_id, device_id, old_value as i64, new_value as i64,
            at.to_rfc3339_opts(SecondsFormat::Secs, true)],
    )?;
    Ok(changed == 1)
}

fn history(
    ledger: &Ledger,
    household_id: &str,
    from: &str,
    to: &str,
) -> Result<Vec<StateEvent>, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT provider_context_id, device_id, old_value, new_value, received_at
         FROM external_state_events
         WHERE household_id = ?1 AND received_at >= ?2 AND received_at <= ?3
         ORDER BY received_at, provider_context_id LIMIT 1001",
    )?;
    let rows = statement.query_map(params![household_id, from, to], |row| {
        Ok(StateEvent {
            context_id: row.get(0)?,
            device_id: row.get(1)?,
            old_value: row.get::<_, i64>(2)? != 0,
            new_value: row.get::<_, i64>(3)? != 0,
            at: row.get(4)?,
        })
    })?;
    let events = rows.collect::<Result<Vec<_>, _>>()?;
    if events.len() > 1000 {
        return Err(LedgerError::Invalid("simulation event limit"));
    }
    Ok(events)
}

fn check_plan(plan: &Plan, household_id: &str) -> Result<(), LedgerError> {
    if plan.schema_version != "1.0"
        || plan.kind != "rule_plan"
        || plan.household_id != household_id
        || !valid_id(&plan.plan_id)
        || !valid_id(&plan.actor.actor_id)
        || plan.steps.is_empty()
        || plan.steps.len() > 32
        || !plan.conditions.is_empty()
    {
        return Err(LedgerError::Invalid("simulation plan"));
    }
    for step in &plan.steps {
        if !valid_id(&step.step_id)
            || !valid_id(&step.device_id)
            || step.capability_id != "power"
            || step.operation != "set"
            || !step.value.is_boolean()
        {
            return Err(LedgerError::Invalid("simulation step"));
        }
    }
    Ok(())
}

/// Evaluate two proposed plans at the same historical trigger occurrence.
/// The function uses no command or trigger write path.
pub fn simulate(
    ledger: &Ledger,
    household_id: &str,
    plans: &[Plan],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Simulation, LedgerError> {
    if plans.is_empty() || plans.len() > 32 || from > to || to - from > Duration::days(30) {
        return Err(LedgerError::Invalid("simulation window"));
    }
    let mut plan_ids = BTreeSet::new();
    for plan in plans {
        check_plan(plan, household_id)?;
        if !plan_ids.insert(plan.plan_id.as_str()) {
            return Err(LedgerError::Invalid("duplicate simulation plan"));
        }
    }
    let from = from.to_rfc3339_opts(SecondsFormat::Secs, true);
    let to = to.to_rfc3339_opts(SecondsFormat::Secs, true);
    let events = history(ledger, household_id, &from, &to)?;
    let mut grouped: BTreeMap<(String, String, String, String), Vec<ConflictSide>> =
        BTreeMap::new();
    let mut actions = 0;
    for plan in plans {
        let occurrences: Vec<(String, String)> = match &plan.trigger {
            Trigger::DeviceState {
                device_id,
                capability_id,
                value,
            } if capability_id == "power" && value.is_boolean() => events
                .iter()
                .filter(|event| {
                    event.device_id == *device_id
                        && event.old_value != event.new_value
                        && Some(event.new_value) == value.as_bool()
                })
                .map(|event| (event.at.clone(), event.context_id.clone()))
                .collect(),
            Trigger::At { at } => {
                let parsed = DateTime::parse_from_rfc3339(at)
                    .map_err(|_| LedgerError::Invalid("simulation trigger time"))?
                    .with_timezone(&Utc)
                    .to_rfc3339_opts(SecondsFormat::Secs, true);
                if parsed >= from && parsed <= to {
                    vec![(parsed.clone(), format!("at:{parsed}"))]
                } else {
                    Vec::new()
                }
            }
            _ => return Err(LedgerError::Invalid("simulation trigger")),
        };
        for (at, trigger_key) in occurrences {
            for step in &plan.steps {
                actions += 1;
                grouped
                    .entry((
                        at.clone(),
                        trigger_key.clone(),
                        step.device_id.clone(),
                        step.capability_id.clone(),
                    ))
                    .or_default()
                    .push(ConflictSide {
                        plan_id: plan.plan_id.clone(),
                        actor_id: plan.actor.actor_id.clone(),
                        value: step.value.as_bool().expect("checked power value"),
                    });
            }
        }
    }
    let conflicts = grouped
        .into_iter()
        .filter_map(|((at, trigger_key, device_id, capability_id), sides)| {
            if sides.iter().any(|side| side.value != sides[0].value) {
                Some(Conflict {
                    at,
                    cause: "opposing_values_on_same_trigger",
                    trigger_key,
                    device_id,
                    capability_id,
                    sides,
                })
            } else {
                None
            }
        })
        .collect();
    Ok(Simulation {
        historical_events: events.len(),
        proposed_actions: actions,
        conflicts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-03T19:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn plan(id: &str, actor: &str, desired: bool) -> Plan {
        serde_json::from_value(json!({
            "schema_version":"1.0", "kind":"rule_plan", "household_id":"home:one",
            "plan_id":id, "revision":1, "actor":{"actor_type":"user","actor_id":actor},
            "trigger":{"type":"device_state","device_id":"ha:switch.motion","capability_id":"power","value":true},
            "conditions":[], "steps":[{"step_id":"step:light","device_id":"ha:light.living",
              "capability_id":"power","operation":"set","value":desired,"depends_on":[],
              "required_role":"member","requires_confirmation":false,"on_failure":"stop"}]
        })).unwrap()
    }

    #[test]
    fn opposing_rules_explain_actor_cause_and_time_without_command() {
        let ledger = Ledger::open(":memory:").unwrap();
        assert!(record_external(
            &ledger,
            "home:one",
            "ctx:one",
            "ha:switch.motion",
            Some(false),
            true,
            at()
        )
        .unwrap());
        assert!(!record_external(
            &ledger,
            "home:one",
            "ctx:one",
            "ha:switch.motion",
            Some(false),
            true,
            at()
        )
        .unwrap());
        let result = simulate(
            &ledger,
            "home:one",
            &[
                plan("plan:on", "user:alice", true),
                plan("plan:off", "user:bob", false),
            ],
            at(),
            at(),
        )
        .unwrap();
        assert_eq!(result.historical_events, 1);
        assert_eq!(result.proposed_actions, 2);
        assert_eq!(result.conflicts.len(), 1);
        assert_eq!(result.conflicts[0].at, "2026-12-03T19:00:00Z");
        assert_eq!(result.conflicts[0].cause, "opposing_values_on_same_trigger");
        assert_eq!(result.conflicts[0].sides[0].actor_id, "user:alice");
        assert_eq!(result.conflicts[0].sides[1].actor_id, "user:bob");
        assert!(ledger.recent("home:one", 10).unwrap().is_empty());
    }
}
