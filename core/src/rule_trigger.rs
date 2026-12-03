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
    use chrono::TimeZone;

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
}
