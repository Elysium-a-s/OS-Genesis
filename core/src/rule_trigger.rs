//! Durable trigger claims. A claim means that a rule became due, not that any
//! device action was sent. The executor in ELYSIUM-466 will consume claims.

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::ledger::{Ledger, LedgerError};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS rule_triggers (
    household_id TEXT NOT NULL,
    plan_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    trigger_json TEXT NOT NULL,
    PRIMARY KEY (household_id, plan_id)
  );
  CREATE TABLE IF NOT EXISTS rule_fires (
    household_id TEXT NOT NULL,
    plan_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    occurrence_key TEXT NOT NULL,
    claimed_at TEXT NOT NULL,
    PRIMARY KEY (household_id, plan_id, revision, occurrence_key)
  );
  CREATE INDEX IF NOT EXISTS rule_fires_recent
    ON rule_fires(household_id, claimed_at);";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Trigger {
    At {
        at: String,
    },
    DeviceState {
        device_id: String,
        capability_id: String,
        value: bool,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuleTrigger {
    pub household_id: String,
    pub plan_id: String,
    pub revision: u64,
    pub trigger: Trigger,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Fire {
    pub household_id: String,
    pub plan_id: String,
    pub revision: u64,
    pub occurrence_key: String,
    pub claimed_at: String,
}

/// A state event without independently verified origin must not start a rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EventOrigin {
    External,
    GenesisCommand,
    Unclassified,
}

/// A matching ledger context is Genesis's own command. An unresolved command
/// to the same target makes attribution uncertain, so it cannot fire a rule.
pub fn classify_origin(
    ledger: &Ledger,
    household_id: &str,
    context_id: Option<&str>,
    device_id: &str,
    value: bool,
) -> Result<EventOrigin, LedgerError> {
    let Some(context_id) = context_id.filter(|id| valid_id(id)) else {
        return Ok(EventOrigin::Unclassified);
    };
    let own: i64 = ledger.connection().query_row(
        "SELECT COUNT(*) FROM command_events e JOIN commands c ON c.command_id = e.command_id
         WHERE c.household_id = ?1
           AND json_extract(e.event_json, '$.evidence.reference') = ?2",
        params![household_id, context_id],
        |row| row.get(0),
    )?;
    if own > 0 {
        return Ok(EventOrigin::GenesisCommand);
    }
    let uncertain: i64 = ledger.connection().query_row(
        "SELECT COUNT(*) FROM commands
         WHERE household_id = ?1
           AND json_extract(snapshot_json, '$.request.device_id') = ?2
           AND json_extract(snapshot_json, '$.request.value') = ?3
           AND json_extract(snapshot_json, '$.status') IN ('accepted', 'sent', 'unknown')",
        params![household_id, device_id, value as i64],
        |row| row.get(0),
    )?;
    if uncertain > 0 {
        return Ok(EventOrigin::Unclassified);
    }
    Ok(EventOrigin::External)
}

pub struct StateChange<'a> {
    pub household_id: &'a str,
    pub device_id: &'a str,
    pub capability_id: &'a str,
    pub old_value: Option<bool>,
    pub new_value: bool,
    /// Stable provider event/context ID. A missing ID cannot be deduplicated.
    pub occurrence_key: Option<&'a str>,
    pub origin: EventOrigin,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

/// Register one trigger revision. Replaying a revision is harmless; a new
/// revision replaces the active definition but never erases previous fires.
pub fn register(ledger: &Ledger, rule: &RuleTrigger) -> Result<(), LedgerError> {
    if !valid_id(&rule.household_id)
        || !valid_id(&rule.plan_id)
        || rule.revision == 0
        || rule.revision > i64::MAX as u64
    {
        return Err(LedgerError::Invalid("rule trigger identity"));
    }
    if let Trigger::At { at } = &rule.trigger {
        if !at.ends_with('Z') || DateTime::parse_from_rfc3339(at).is_err() {
            return Err(LedgerError::Invalid("rule trigger time"));
        }
    }
    if let Trigger::DeviceState {
        device_id,
        capability_id,
        ..
    } = &rule.trigger
    {
        if !valid_id(device_id) || !valid_id(capability_id) {
            return Err(LedgerError::Invalid("rule trigger capability"));
        }
    }
    let serialized = serde_json::to_string(&rule.trigger)?;
    let existing: Option<(i64, String)> = ledger
        .connection()
        .query_row(
            "SELECT revision, trigger_json FROM rule_triggers
         WHERE household_id = ?1 AND plan_id = ?2",
            params![&rule.household_id, &rule.plan_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((revision, previous)) = existing {
        if revision > rule.revision as i64
            || (revision == rule.revision as i64 && previous != serialized)
        {
            return Err(LedgerError::Invalid("rule trigger revision"));
        }
        if revision == rule.revision as i64 {
            return Ok(());
        }
    }
    ledger.connection().execute(
        "INSERT INTO rule_triggers (household_id, plan_id, revision, trigger_json)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(household_id, plan_id) DO UPDATE SET
           revision = excluded.revision, trigger_json = excluded.trigger_json
         WHERE excluded.revision > rule_triggers.revision",
        params![
            &rule.household_id,
            &rule.plan_id,
            rule.revision as i64,
            serialized
        ],
    )?;
    Ok(())
}

/// Stops a rule from firing (ELYSIUM-481: the automation went back to HA).
/// The approved plan and every past fire stay; only the active trigger goes.
pub fn deactivate(ledger: &Ledger, household_id: &str, plan_id: &str) -> Result<bool, LedgerError> {
    Ok(ledger.connection().execute(
        "DELETE FROM rule_triggers WHERE household_id = ?1 AND plan_id = ?2",
        params![household_id, plan_id],
    )? == 1)
}

/// The active trigger revision of every rule of the household.
pub fn active_rules(ledger: &Ledger, household_id: &str) -> Result<Vec<RuleTrigger>, LedgerError> {
    active(ledger, household_id)
}

fn active(ledger: &Ledger, household_id: &str) -> Result<Vec<RuleTrigger>, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT plan_id, revision, trigger_json FROM rule_triggers WHERE household_id = ?1",
    )?;
    let rows = statement.query_map([household_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut rules = Vec::new();
    for row in rows {
        let (plan_id, revision, serialized) = row?;
        rules.push(RuleTrigger {
            household_id: household_id.to_owned(),
            plan_id,
            revision: revision as u64,
            trigger: serde_json::from_str(&serialized)?,
        });
    }
    Ok(rules)
}

fn claim(
    ledger: &Ledger,
    rule: &RuleTrigger,
    occurrence_key: &str,
    now: DateTime<Utc>,
) -> Result<Option<Fire>, LedgerError> {
    let claimed_at = now.to_rfc3339_opts(SecondsFormat::Secs, true);
    let changed = ledger.connection().execute(
        "INSERT OR IGNORE INTO rule_fires
         (household_id, plan_id, revision, occurrence_key, claimed_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            &rule.household_id,
            &rule.plan_id,
            rule.revision as i64,
            occurrence_key,
            &claimed_at
        ],
    )?;
    Ok((changed == 1).then(|| Fire {
        household_id: rule.household_id.clone(),
        plan_id: rule.plan_id.clone(),
        revision: rule.revision,
        occurrence_key: occurrence_key.to_owned(),
        claimed_at,
    }))
}

pub fn due(
    ledger: &Ledger,
    household_id: &str,
    now: DateTime<Utc>,
) -> Result<Vec<Fire>, LedgerError> {
    let mut fires = Vec::new();
    for rule in active(ledger, household_id)? {
        if let Trigger::At { at } = &rule.trigger {
            let scheduled = DateTime::parse_from_rfc3339(at)
                .map_err(|_| LedgerError::Invalid("stored rule trigger time"))?;
            if scheduled.with_timezone(&Utc) <= now {
                if let Some(fire) = claim(ledger, &rule, &format!("at:{at}"), now.clone())? {
                    fires.push(fire);
                }
            }
        }
    }
    Ok(fires)
}

pub fn state_changed(
    ledger: &Ledger,
    change: StateChange<'_>,
    now: DateTime<Utc>,
) -> Result<Vec<Fire>, LedgerError> {
    if change.origin != EventOrigin::External
        || change.old_value.is_none()
        || change.old_value == Some(change.new_value)
    {
        return Ok(Vec::new());
    }
    let Some(occurrence_key) = change.occurrence_key.filter(|key| valid_id(key)) else {
        return Ok(Vec::new());
    };
    let mut fires = Vec::new();
    for rule in active(ledger, change.household_id)? {
        if let Trigger::DeviceState {
            device_id,
            capability_id,
            value,
        } = &rule.trigger
        {
            if device_id == change.device_id
                && capability_id == change.capability_id
                && *value == change.new_value
            {
                if let Some(fire) = claim(ledger, &rule, occurrence_key, now.clone())? {
                    fires.push(fire);
                }
            }
        }
    }
    Ok(fires)
}

pub fn fire_count(ledger: &Ledger, household_id: &str) -> Result<i64, LedgerError> {
    Ok(ledger.connection().query_row(
        "SELECT COUNT(*) FROM rule_fires WHERE household_id = ?1",
        [household_id],
        |row| row.get(0),
    )?)
}

pub fn recent_fires(ledger: &Ledger, household_id: &str) -> Result<Vec<Fire>, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT plan_id, revision, occurrence_key, claimed_at FROM rule_fires
         WHERE household_id = ?1 ORDER BY claimed_at DESC, plan_id LIMIT 100",
    )?;
    let rows = statement.query_map([household_id], |row| {
        Ok(Fire {
            household_id: household_id.to_owned(),
            plan_id: row.get(0)?,
            revision: row.get::<_, i64>(1)? as u64,
            occurrence_key: row.get(2)?,
            claimed_at: row.get(3)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(LedgerError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{Actor, ActorType, CommandRequest, Evidence, EvidenceKind, Status};
    use chrono::TimeZone;
    use serde_json::json;

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 3, hour, 0, 0).unwrap()
    }

    fn time_rule() -> RuleTrigger {
        RuleTrigger {
            household_id: "home:one".to_owned(),
            plan_id: "plan:night".to_owned(),
            revision: 1,
            trigger: Trigger::At {
                at: at(20).to_rfc3339_opts(SecondsFormat::Secs, true),
            },
        }
    }

    #[test]
    fn time_trigger_is_claimed_once_even_after_restart() {
        let path =
            std::env::temp_dir().join(format!("genesis-rule-{}.sqlite3", uuid::Uuid::new_v4()));
        {
            let ledger = Ledger::open(&path).unwrap();
            register(&ledger, &time_rule()).unwrap();
            assert!(due(&ledger, "home:one", at(19)).unwrap().is_empty());
            assert_eq!(due(&ledger, "home:one", at(20)).unwrap().len(), 1);
            assert!(due(&ledger, "home:one", at(21)).unwrap().is_empty());
            assert_eq!(fire_count(&ledger, "home:one").unwrap(), 1);
            assert_eq!(fire_count(&ledger, "home:other").unwrap(), 0);
        }
        {
            let ledger = Ledger::open(&path).unwrap();
            assert!(due(&ledger, "home:one", at(21)).unwrap().is_empty());
            assert_eq!(fire_count(&ledger, "home:one").unwrap(), 1);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn state_trigger_requires_known_external_transition_and_deduplicates() {
        let ledger = Ledger::open(":memory:").unwrap();
        register(
            &ledger,
            &RuleTrigger {
                household_id: "home:one".to_owned(),
                plan_id: "plan:light".to_owned(),
                revision: 1,
                trigger: Trigger::DeviceState {
                    device_id: "ha:light.living".to_owned(),
                    capability_id: "power".to_owned(),
                    value: true,
                },
            },
        )
        .unwrap();
        let change = |origin, old_value, occurrence_key| StateChange {
            household_id: "home:one",
            device_id: "ha:light.living",
            capability_id: "power",
            old_value,
            new_value: true,
            occurrence_key,
            origin,
        };
        assert!(state_changed(
            &ledger,
            change(EventOrigin::Unclassified, Some(false), Some("ctx:1")),
            at(20)
        )
        .unwrap()
        .is_empty());
        assert!(state_changed(
            &ledger,
            change(EventOrigin::GenesisCommand, Some(false), Some("ctx:1")),
            at(20)
        )
        .unwrap()
        .is_empty());
        assert!(state_changed(
            &ledger,
            change(EventOrigin::External, None, Some("ctx:1")),
            at(20)
        )
        .unwrap()
        .is_empty());
        assert!(state_changed(
            &ledger,
            change(EventOrigin::External, Some(false), None),
            at(20)
        )
        .unwrap()
        .is_empty());
        assert_eq!(
            state_changed(
                &ledger,
                change(EventOrigin::External, Some(false), Some("ctx:1")),
                at(20)
            )
            .unwrap()
            .len(),
            1
        );
        assert!(state_changed(
            &ledger,
            change(EventOrigin::External, Some(false), Some("ctx:1")),
            at(21)
        )
        .unwrap()
        .is_empty());
        assert_eq!(fire_count(&ledger, "home:one").unwrap(), 1);
    }

    #[test]
    fn older_revision_cannot_replace_active_trigger() {
        let ledger = Ledger::open(":memory:").unwrap();
        let mut rule = time_rule();
        rule.revision = 2;
        register(&ledger, &rule).unwrap();
        register(&ledger, &rule).unwrap();
        rule.trigger = Trigger::At {
            at: at(19).to_rfc3339_opts(SecondsFormat::Secs, true),
        };
        assert!(register(&ledger, &rule).is_err());
        rule.revision = 1;
        assert!(register(&ledger, &rule).is_err());
        assert!(due(&ledger, "home:one", at(19)).unwrap().is_empty());
        assert_eq!(due(&ledger, "home:one", at(20)).unwrap()[0].revision, 2);
    }

    #[test]
    fn provider_context_and_uncertain_command_are_not_external_events() {
        let mut ledger = Ledger::open(":memory:").unwrap();
        assert_eq!(
            classify_origin(
                &ledger,
                "home:one",
                Some("ctx:other"),
                "ha:light.living",
                true
            )
            .unwrap(),
            EventOrigin::External
        );
        let actor = Actor {
            actor_type: ActorType::User,
            actor_id: "user:one".to_owned(),
        };
        ledger
            .accept(CommandRequest {
                household_id: "home:one".to_owned(),
                command_id: "cmd:one".to_owned(),
                device_id: "ha:light.living".to_owned(),
                capability_id: "power".to_owned(),
                value: json!(true),
                actor: actor.clone(),
                idempotency_key: "idem:one".to_owned(),
                correlation_id: "corr:one".to_owned(),
            })
            .unwrap();
        ledger
            .transition(
                "cmd:one",
                Status::Unknown,
                actor,
                None,
                Some("result_unverified".to_owned()),
            )
            .unwrap();
        assert_eq!(
            classify_origin(
                &ledger,
                "home:one",
                Some("ctx:other"),
                "ha:light.living",
                true
            )
            .unwrap(),
            EventOrigin::Unclassified
        );
        assert_eq!(
            classify_origin(&ledger, "home:one", None, "ha:light.living", true).unwrap(),
            EventOrigin::Unclassified
        );
        let actor = Actor {
            actor_type: ActorType::User,
            actor_id: "user:one".to_owned(),
        };
        ledger
            .accept(CommandRequest {
                household_id: "home:one".to_owned(),
                command_id: "cmd:two".to_owned(),
                device_id: "ha:light.living".to_owned(),
                capability_id: "power".to_owned(),
                value: json!(true),
                actor: actor.clone(),
                idempotency_key: "idem:two".to_owned(),
                correlation_id: "corr:two".to_owned(),
            })
            .unwrap();
        ledger
            .transition("cmd:two", Status::Sent, actor.clone(), None, None)
            .unwrap();
        ledger
            .transition(
                "cmd:two",
                Status::ProviderConfirmed,
                actor,
                Some(Evidence {
                    kind: EvidenceKind::ProviderAck,
                    reference: "ctx:own".to_owned(),
                    at: "2026-12-03T20:00:00Z".to_owned(),
                }),
                None,
            )
            .unwrap();
        assert_eq!(
            classify_origin(
                &ledger,
                "home:one",
                Some("ctx:own"),
                "ha:light.living",
                true
            )
            .unwrap(),
            EventOrigin::GenesisCommand
        );
    }
}
