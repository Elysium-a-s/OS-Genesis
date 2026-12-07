//! Durable plan-run reservations. A repeated run ID returns its first result;
//! an interrupted run is unknown and is never sent again automatically.
//!
//! ELYSIUM-503 adds what a run did besides its first command per step:
//! bounded retries of a command that provably never reached Home Assistant,
//! compensations (undoing earlier steps after a failure) and the incident a
//! run leaves when it could not prove a safe undo. Owner-approved plans with
//! a time or state trigger are stored here at their exact revision; a fire of
//! that revision runs the stored document, never a newer edit.

use chrono::{SecondsFormat, Utc};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    ledger::{Ledger, LedgerError, Snapshot, Status},
    rule_plan::Plan,
    rule_trigger::Fire,
};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS plan_runs (
    run_id TEXT PRIMARY KEY,
    household_id TEXT NOT NULL,
    plan_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    plan_json TEXT NOT NULL,
    state TEXT NOT NULL,
    created_at TEXT NOT NULL
  );
  CREATE TABLE IF NOT EXISTS plan_run_steps (
    run_id TEXT NOT NULL REFERENCES plan_runs(run_id),
    step_id TEXT NOT NULL,
    command_id TEXT NOT NULL,
    outcome TEXT NOT NULL,
    PRIMARY KEY (run_id, step_id)
  );
  CREATE TABLE IF NOT EXISTS plan_run_actions (
    run_id TEXT NOT NULL REFERENCES plan_runs(run_id),
    sequence INTEGER NOT NULL,
    step_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('retry', 'compensation', 'compensation_skipped')),
    command_id TEXT,
    outcome TEXT NOT NULL,
    detail TEXT,
    at TEXT NOT NULL,
    PRIMARY KEY (run_id, sequence)
  );
  CREATE TABLE IF NOT EXISTS plan_run_incidents (
    incident_id TEXT PRIMARY KEY,
    household_id TEXT NOT NULL,
    run_id TEXT NOT NULL REFERENCES plan_runs(run_id),
    reason TEXT NOT NULL,
    at TEXT NOT NULL,
    resolved_at TEXT
  );
  CREATE TABLE IF NOT EXISTS approved_plans (
    household_id TEXT NOT NULL,
    plan_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    plan_json TEXT NOT NULL,
    approved_by TEXT NOT NULL,
    approved_at TEXT NOT NULL,
    PRIMARY KEY (household_id, plan_id, revision)
  );
  CREATE TABLE IF NOT EXISTS rule_fire_outcomes (
    household_id TEXT NOT NULL,
    plan_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    occurrence_key TEXT NOT NULL,
    outcome TEXT NOT NULL,
    run_id TEXT,
    at TEXT NOT NULL,
    PRIMARY KEY (household_id, plan_id, revision, occurrence_key)
  );";

/// `compensated`: a step failed and every earlier change was proven undone.
/// A run that ended `unknown` (no proof of the final device state, or an undo
/// that could not be proven safe) keeps an incident until the owner resolves it.
const RUN_STATES: [&str; 4] = ["completed", "failed", "unknown", "compensated"];

#[derive(Clone, Debug, Serialize)]
pub struct StepReceipt {
    pub step_id: String,
    pub command_id: String,
    pub outcome: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ActionReceipt {
    pub step_id: String,
    /// `retry`, `compensation` or `compensation_skipped`.
    pub kind: String,
    pub command_id: Option<String>,
    pub outcome: String,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Incident {
    pub incident_id: String,
    pub run_id: String,
    pub reason: String,
    pub at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct RunReceipt {
    pub run_id: String,
    pub household_id: String,
    pub plan_id: String,
    pub revision: u64,
    pub state: String,
    pub steps: Vec<StepReceipt>,
    pub actions: Vec<ActionReceipt>,
    pub incidents: Vec<Incident>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

fn receipt(ledger: &Ledger, run_id: &str) -> Result<Option<RunReceipt>, LedgerError> {
    let row: Option<(String, String, i64, String)> = ledger
        .connection()
        .query_row(
            "SELECT household_id, plan_id, revision, state FROM plan_runs WHERE run_id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((household_id, plan_id, revision, state)) = row else {
        return Ok(None);
    };
    let mut statement = ledger.connection().prepare(
        "SELECT step_id, command_id, outcome FROM plan_run_steps WHERE run_id = ?1 ORDER BY rowid",
    )?;
    let steps = statement
        .query_map([run_id], |row| {
            Ok(StepReceipt {
                step_id: row.get(0)?,
                command_id: row.get(1)?,
                outcome: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut statement = ledger.connection().prepare(
        "SELECT step_id, kind, command_id, outcome, detail FROM plan_run_actions
         WHERE run_id = ?1 ORDER BY sequence",
    )?;
    let actions = statement
        .query_map([run_id], |row| {
            Ok(ActionReceipt {
                step_id: row.get(0)?,
                kind: row.get(1)?,
                command_id: row.get(2)?,
                outcome: row.get(3)?,
                detail: row.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut statement = ledger.connection().prepare(
        "SELECT incident_id, run_id, reason, at FROM plan_run_incidents
         WHERE run_id = ?1 AND resolved_at IS NULL ORDER BY at, incident_id",
    )?;
    let incidents = statement
        .query_map([run_id], incident_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(RunReceipt {
        run_id: run_id.to_owned(),
        household_id,
        plan_id,
        revision: revision as u64,
        state,
        steps,
        actions,
        incidents,
    }))
}

fn incident_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Incident> {
    Ok(Incident {
        incident_id: row.get(0)?,
        run_id: row.get(1)?,
        reason: row.get(2)?,
        at: row.get(3)?,
    })
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// A new run is reserved before any physical action. Existing runs never resume.
pub fn start(
    ledger: &Ledger,
    run_id: &str,
    plan: &Plan,
) -> Result<(RunReceipt, bool), LedgerError> {
    if !valid_id(run_id) || plan.revision > i64::MAX as u64 {
        return Err(LedgerError::Invalid("plan run identity"));
    }
    let serialized = serde_json::to_string(plan)?;
    let existing: Option<String> = ledger
        .connection()
        .query_row(
            "SELECT plan_json FROM plan_runs WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(previous) = existing {
        if previous != serialized {
            return Err(LedgerError::IdempotencyConflict);
        }
        return Ok((
            receipt(ledger, run_id)?.ok_or(LedgerError::NotFound)?,
            false,
        ));
    }
    ledger.connection().execute(
        "INSERT INTO plan_runs (run_id, household_id, plan_id, revision, plan_json, state, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'running', ?6)",
        params![run_id, &plan.household_id, &plan.plan_id, plan.revision as i64,
            serialized, Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)],
    )?;
    Ok((receipt(ledger, run_id)?.ok_or(LedgerError::NotFound)?, true))
}

pub fn reserve_step(
    ledger: &Ledger,
    run_id: &str,
    step_id: &str,
    command_id: &str,
) -> Result<(), LedgerError> {
    if !valid_id(step_id) || !valid_id(command_id) {
        return Err(LedgerError::Invalid("plan step identity"));
    }
    ledger.connection().execute(
        "INSERT INTO plan_run_steps (run_id, step_id, command_id, outcome) VALUES (?1, ?2, ?3, 'reserved')",
        params![run_id, step_id, command_id],
    )?;
    Ok(())
}

pub fn settle_step(
    ledger: &Ledger,
    run_id: &str,
    step_id: &str,
    status: Status,
) -> Result<(), LedgerError> {
    let outcome = serde_json::to_value(status)?
        .as_str()
        .ok_or(LedgerError::Invalid("plan step status"))?
        .to_owned();
    let changed = ledger.connection().execute(
        "UPDATE plan_run_steps SET outcome = ?3 WHERE run_id = ?1 AND step_id = ?2 AND outcome = 'reserved'",
        params![run_id, step_id, outcome],
    )?;
    if changed != 1 {
        return Err(LedgerError::InvalidTransition);
    }
    Ok(())
}

/// A retry replaces the step's command: the step's outcome is its last attempt.
pub fn retry_step(
    ledger: &Ledger,
    run_id: &str,
    step_id: &str,
    command_id: &str,
) -> Result<(), LedgerError> {
    if !valid_id(command_id) {
        return Err(LedgerError::Invalid("plan step identity"));
    }
    let changed = ledger.connection().execute(
        "UPDATE plan_run_steps SET command_id = ?3, outcome = 'reserved'
         WHERE run_id = ?1 AND step_id = ?2 AND outcome = 'failed'",
        params![run_id, step_id, command_id],
    )?;
    if changed != 1 {
        return Err(LedgerError::InvalidTransition);
    }
    record_action(
        ledger,
        run_id,
        step_id,
        "retry",
        Some(command_id),
        "reserved",
        None,
    )
}

pub fn record_action(
    ledger: &Ledger,
    run_id: &str,
    step_id: &str,
    kind: &str,
    command_id: Option<&str>,
    outcome: &str,
    detail: Option<&str>,
) -> Result<(), LedgerError> {
    ledger.connection().execute(
        "INSERT INTO plan_run_actions (run_id, sequence, step_id, kind, command_id, outcome, detail, at)
         VALUES (?1, (SELECT COALESCE(MAX(sequence), 0) + 1 FROM plan_run_actions WHERE run_id = ?1),
                 ?2, ?3, ?4, ?5, ?6, ?7)",
        params![run_id, step_id, kind, command_id, outcome, detail, now()],
    )?;
    Ok(())
}

/// Settles the newest open action of a step (a retry or a compensation).
pub fn settle_action(
    ledger: &Ledger,
    run_id: &str,
    step_id: &str,
    status: Status,
) -> Result<(), LedgerError> {
    let outcome = serde_json::to_value(status)?
        .as_str()
        .ok_or(LedgerError::Invalid("plan action status"))?
        .to_owned();
    let changed = ledger.connection().execute(
        "UPDATE plan_run_actions SET outcome = ?3
         WHERE run_id = ?1 AND step_id = ?2 AND outcome = 'reserved'
           AND sequence = (SELECT MAX(sequence) FROM plan_run_actions WHERE run_id = ?1 AND step_id = ?2)",
        params![run_id, step_id, outcome],
    )?;
    if changed != 1 {
        return Err(LedgerError::InvalidTransition);
    }
    Ok(())
}

pub fn open_incident(
    ledger: &Ledger,
    household_id: &str,
    run_id: &str,
    reason: &str,
) -> Result<Incident, LedgerError> {
    let incident = Incident {
        incident_id: format!("plan_run_uncertain:{run_id}"),
        run_id: run_id.to_owned(),
        reason: reason.to_owned(),
        at: now(),
    };
    ledger.connection().execute(
        "INSERT OR IGNORE INTO plan_run_incidents (incident_id, household_id, run_id, reason, at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            &incident.incident_id,
            household_id,
            run_id,
            &incident.reason,
            &incident.at
        ],
    )?;
    Ok(incident)
}

/// The owner has looked at the devices; the incident leaves the alert feed.
/// The run itself stays `unknown`: resolving does not invent a result.
pub fn resolve_incident(
    ledger: &Ledger,
    household_id: &str,
    incident_id: &str,
) -> Result<bool, LedgerError> {
    Ok(ledger.connection().execute(
        "UPDATE plan_run_incidents SET resolved_at = ?3
         WHERE household_id = ?1 AND incident_id = ?2 AND resolved_at IS NULL",
        params![household_id, incident_id, now()],
    )? == 1)
}

/// Commands accepted after `command_id` that did not provably fail. Any of
/// them may have changed a device after the step this run wants to undo.
pub fn later_commands(
    ledger: &Ledger,
    household_id: &str,
    command_id: &str,
) -> Result<Vec<Snapshot>, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT snapshot_json FROM commands
         WHERE household_id = ?1
           AND rowid > (SELECT rowid FROM commands WHERE command_id = ?2)
           AND json_extract(snapshot_json, '$.status') != 'failed'
         ORDER BY rowid LIMIT 500",
    )?;
    let rows = statement
        .query_map(params![household_id, command_id], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.iter()
        .map(|json| serde_json::from_str(json).map_err(LedgerError::from))
        .collect()
}

/// Open incidents of the household, for the critical alert feed.
pub fn open_incidents(ledger: &Ledger, household_id: &str) -> Result<Vec<Incident>, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT incident_id, run_id, reason, at FROM plan_run_incidents
         WHERE household_id = ?1 AND resolved_at IS NULL ORDER BY at, incident_id LIMIT 50",
    )?;
    let incidents = statement
        .query_map([household_id], incident_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(incidents)
}

/// The command this run sent last for a step.
pub fn step_command(
    ledger: &Ledger,
    run_id: &str,
    step_id: &str,
) -> Result<Option<String>, LedgerError> {
    Ok(ledger
        .connection()
        .query_row(
            "SELECT command_id FROM plan_run_steps WHERE run_id = ?1 AND step_id = ?2",
            params![run_id, step_id],
            |row| row.get(0),
        )
        .optional()?)
}

// ---- owner-approved plans (ELYSIUM-503) ---------------------------------

/// Stores the owner-approved document of one revision. The same revision is
/// immutable: approving it again with other content is refused.
pub fn approve(ledger: &Ledger, plan: &Plan, approved_by: &str) -> Result<(), LedgerError> {
    if !valid_id(&plan.plan_id) || plan.revision == 0 || plan.revision > i64::MAX as u64 {
        return Err(LedgerError::Invalid("approved plan identity"));
    }
    let serialized = serde_json::to_string(plan)?;
    let existing: Option<String> = ledger
        .connection()
        .query_row(
            "SELECT plan_json FROM approved_plans
             WHERE household_id = ?1 AND plan_id = ?2 AND revision = ?3",
            params![&plan.household_id, &plan.plan_id, plan.revision as i64],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(previous) = existing {
        return if previous == serialized {
            Ok(())
        } else {
            Err(LedgerError::IdempotencyConflict)
        };
    }
    ledger.connection().execute(
        "INSERT INTO approved_plans (household_id, plan_id, revision, plan_json, approved_by, approved_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![&plan.household_id, &plan.plan_id, plan.revision as i64, serialized, approved_by, now()],
    )?;
    Ok(())
}

/// The highest approved revision of a plan, if any.
pub fn latest_approved(
    ledger: &Ledger,
    household_id: &str,
    plan_id: &str,
) -> Result<Option<Plan>, LedgerError> {
    let json: Option<String> = ledger
        .connection()
        .query_row(
            "SELECT plan_json FROM approved_plans WHERE household_id = ?1 AND plan_id = ?2
             ORDER BY revision DESC LIMIT 1",
            params![household_id, plan_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(json.map(|json| serde_json::from_str(&json)).transpose()?)
}

pub fn approved(
    ledger: &Ledger,
    household_id: &str,
    plan_id: &str,
    revision: u64,
) -> Result<Option<(Plan, String)>, LedgerError> {
    let row: Option<(String, String)> = ledger
        .connection()
        .query_row(
            "SELECT plan_json, approved_by FROM approved_plans
             WHERE household_id = ?1 AND plan_id = ?2 AND revision = ?3",
            params![household_id, plan_id, revision as i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match row {
        Some((json, by)) => Ok(Some((serde_json::from_str(&json)?, by))),
        None => Ok(None),
    }
}

/// Whether the owner who approved a plan may still act. An owner bound to a
/// paired credential loses that right with the credential; the unit's static
/// owner token has no credential row and stays valid.
pub fn approver_active(
    ledger: &Ledger,
    household_id: &str,
    actor_id: &str,
) -> Result<bool, LedgerError> {
    let (total, active): (i64, i64) = ledger.connection().query_row(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN revoked_at IS NULL AND role = 'owner' THEN 1 ELSE 0 END), 0)
         FROM credentials WHERE household_id = ?1 AND actor_id = ?2",
        params![household_id, actor_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(total == 0 || active > 0)
}

/// The run ID of one trigger occurrence: the same fire always maps to the
/// same run, so a restart never starts it twice.
pub fn run_id_for_fire(plan_id: &str, revision: u64, occurrence_key: &str) -> String {
    let digest = Sha256::digest(format!("{plan_id}\n{revision}\n{occurrence_key}").as_bytes());
    let hex: String = digest
        .iter()
        .take(12)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("fire:{hex}")
}

/// Trigger fires of the household that the executor has not decided yet,
/// oldest first. A fire whose run was reserved just before a restart is still
/// listed; its deterministic run ID then finds the existing run instead of
/// starting a second one.
pub fn unhandled_fires(ledger: &Ledger, household_id: &str) -> Result<Vec<Fire>, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT f.plan_id, f.revision, f.occurrence_key, f.claimed_at FROM rule_fires f
         LEFT JOIN rule_fire_outcomes o
           ON o.household_id = f.household_id AND o.plan_id = f.plan_id
          AND o.revision = f.revision AND o.occurrence_key = f.occurrence_key
         WHERE f.household_id = ?1 AND o.outcome IS NULL
         ORDER BY f.claimed_at, f.plan_id, f.occurrence_key LIMIT 100",
    )?;
    let fires = statement
        .query_map([household_id], |row| {
            Ok(Fire {
                household_id: household_id.to_owned(),
                plan_id: row.get(0)?,
                revision: row.get::<_, i64>(1)? as u64,
                occurrence_key: row.get(2)?,
                claimed_at: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(fires)
}

/// `run` with the run ID, or `skipped:<reason>` without one. First write wins.
pub fn record_fire_outcome(
    ledger: &Ledger,
    fire: &Fire,
    outcome: &str,
    run_id: Option<&str>,
) -> Result<(), LedgerError> {
    ledger.connection().execute(
        "INSERT OR IGNORE INTO rule_fire_outcomes
           (household_id, plan_id, revision, occurrence_key, outcome, run_id, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            &fire.household_id,
            &fire.plan_id,
            fire.revision as i64,
            &fire.occurrence_key,
            outcome,
            run_id,
            now()
        ],
    )?;
    Ok(())
}

pub fn fire_outcome(
    ledger: &Ledger,
    fire: &Fire,
) -> Result<Option<(String, Option<String>)>, LedgerError> {
    Ok(ledger
        .connection()
        .query_row(
            "SELECT outcome, run_id FROM rule_fire_outcomes
             WHERE household_id = ?1 AND plan_id = ?2 AND revision = ?3 AND occurrence_key = ?4",
            params![
                &fire.household_id,
                &fire.plan_id,
                fire.revision as i64,
                &fire.occurrence_key
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

pub fn finish(ledger: &Ledger, run_id: &str, state: &str) -> Result<RunReceipt, LedgerError> {
    if !RUN_STATES.contains(&state) {
        return Err(LedgerError::Invalid("plan run state"));
    }
    let changed = ledger.connection().execute(
        "UPDATE plan_runs SET state = ?2 WHERE run_id = ?1 AND state = 'running'",
        params![run_id, state],
    )?;
    if changed != 1 {
        return Err(LedgerError::InvalidTransition);
    }
    receipt(ledger, run_id)?.ok_or(LedgerError::NotFound)
}

/// On restart, a reserved action may already have reached HA. Never replay
/// it: the run becomes `unknown` and the owner gets an incident.
pub fn adopt_interrupted(ledger: &Ledger) -> Result<usize, LedgerError> {
    let mut statement = ledger
        .connection()
        .prepare("SELECT run_id, household_id FROM plan_runs WHERE state = 'running'")?;
    let runs = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (run_id, household_id) in &runs {
        ledger.connection().execute(
            "UPDATE plan_runs SET state = 'unknown' WHERE run_id = ?1 AND state = 'running'",
            [run_id],
        )?;
        open_incident(ledger, household_id, run_id, "interrupted")?;
    }
    Ok(runs.len())
}

pub fn get(
    ledger: &Ledger,
    household_id: &str,
    run_id: &str,
) -> Result<Option<RunReceipt>, LedgerError> {
    Ok(receipt(ledger, run_id)?.filter(|run| run.household_id == household_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Plan {
        serde_json::from_str(include_str!(
            "../../contracts/rules/v1/examples/light-manual.json"
        ))
        .unwrap()
    }

    #[test]
    fn restart_and_duplicate_never_reserve_a_second_run() {
        let path =
            std::env::temp_dir().join(format!("genesis-plan-run-{}.sqlite", uuid::Uuid::new_v4()));
        let ledger = Ledger::open(&path).unwrap();
        let plan = plan();
        assert!(start(&ledger, "run:one", &plan).unwrap().1);
        reserve_step(&ledger, "run:one", "step:light", "cmd:one").unwrap();
        drop(ledger);
        let ledger = Ledger::open(&path).unwrap();
        assert_eq!(adopt_interrupted(&ledger).unwrap(), 1);
        let (old, created) = start(&ledger, "run:one", &plan).unwrap();
        assert!(!created);
        assert_eq!(old.state, "unknown");
        assert_eq!(old.incidents[0].reason, "interrupted");
        assert_eq!(old.steps.len(), 1);
        assert_eq!(old.steps[0].command_id, "cmd:one");
        assert!(get(&ledger, "other", "run:one").unwrap().is_none());
        drop(ledger);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn an_approved_revision_is_immutable_and_its_fire_maps_to_one_run() {
        let ledger = Ledger::open(":memory:").unwrap();
        let mut plan = plan();
        approve(&ledger, &plan, "pilot-owner").unwrap();
        approve(&ledger, &plan, "pilot-owner").unwrap();
        let (stored, by) = approved(&ledger, &plan.household_id, &plan.plan_id, 1)
            .unwrap()
            .unwrap();
        assert_eq!(by, "pilot-owner");
        assert_eq!(stored.revision, 1);
        plan.steps[0].value = serde_json::Value::Bool(false);
        assert!(matches!(
            approve(&ledger, &plan, "pilot-owner"),
            Err(LedgerError::IdempotencyConflict)
        ));
        assert!(approved(&ledger, &plan.household_id, &plan.plan_id, 2)
            .unwrap()
            .is_none());
        let run = run_id_for_fire("plan:a", 1, "at:2026-12-06T20:00:00Z");
        assert_eq!(run, run_id_for_fire("plan:a", 1, "at:2026-12-06T20:00:00Z"));
        assert_ne!(run, run_id_for_fire("plan:a", 2, "at:2026-12-06T20:00:00Z"));
        assert!(valid_id(&run) && run.starts_with("fire:"));
    }

    #[test]
    fn a_revoked_owner_credential_stops_its_approvals() {
        let ledger = Ledger::open(":memory:").unwrap();
        // The unit's configured owner token has no credential row.
        assert!(approver_active(&ledger, "home", "pilot-owner").unwrap());
        ledger
            .connection()
            .execute_batch(
                "INSERT INTO pairings VALUES ('p1', 'home', 'owner', 'owner:anna', 'h1', 'x', 't', 't', 't');
                 INSERT INTO credentials (credential_id, household_id, role, actor_id, token_hash, pairing_id, issued_at)
                   VALUES ('c1', 'home', 'owner', 'owner:anna', 'th1', 'p1', 't');",
            )
            .unwrap();
        assert!(approver_active(&ledger, "home", "owner:anna").unwrap());
        ledger
            .connection()
            .execute(
                "UPDATE credentials SET revoked_at = 't2' WHERE credential_id = 'c1'",
                [],
            )
            .unwrap();
        assert!(!approver_active(&ledger, "home", "owner:anna").unwrap());
    }

    #[test]
    fn retries_and_undos_are_kept_on_the_run() {
        let ledger = Ledger::open(":memory:").unwrap();
        let plan = plan();
        start(&ledger, "run:one", &plan).unwrap();
        reserve_step(&ledger, "run:one", "step:light", "cmd:one").unwrap();
        // Only a failed step can be retried.
        assert!(matches!(
            retry_step(&ledger, "run:one", "step:light", "cmd:two"),
            Err(LedgerError::InvalidTransition)
        ));
        settle_step(&ledger, "run:one", "step:light", Status::Failed).unwrap();
        retry_step(&ledger, "run:one", "step:light", "cmd:two").unwrap();
        settle_step(&ledger, "run:one", "step:light", Status::DeviceConfirmed).unwrap();
        settle_action(&ledger, "run:one", "step:light", Status::DeviceConfirmed).unwrap();
        record_action(
            &ledger,
            "run:one",
            "step:light",
            "compensation_skipped",
            None,
            "unsafe",
            Some("newer_action"),
        )
        .unwrap();
        open_incident(
            &ledger,
            &plan.household_id,
            "run:one",
            "compensation_unsafe:newer_action",
        )
        .unwrap();
        let run = finish(&ledger, "run:one", "unknown").unwrap();
        assert_eq!(run.steps[0].command_id, "cmd:two");
        assert_eq!(run.steps[0].outcome, "device_confirmed");
        assert_eq!(run.actions.len(), 2);
        assert_eq!(run.actions[0].kind, "retry");
        assert_eq!(run.actions[0].outcome, "device_confirmed");
        assert_eq!(run.actions[1].detail.as_deref(), Some("newer_action"));
        assert_eq!(run.incidents.len(), 1);
        assert!(matches!(
            finish(&ledger, "run:one", "skipped"),
            Err(LedgerError::Invalid(_))
        ));
        assert_eq!(
            open_incidents(&ledger, &plan.household_id).unwrap().len(),
            1
        );
        assert!(
            resolve_incident(&ledger, &plan.household_id, &run.incidents[0].incident_id).unwrap()
        );
        assert!(
            !resolve_incident(&ledger, &plan.household_id, &run.incidents[0].incident_id).unwrap()
        );
        assert!(open_incidents(&ledger, &plan.household_id)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn reused_run_id_with_different_plan_is_refused() {
        let ledger = Ledger::open(":memory:").unwrap();
        let mut plan = plan();
        start(&ledger, "run:one", &plan).unwrap();
        plan.revision = 2;
        assert!(matches!(
            start(&ledger, "run:one", &plan),
            Err(LedgerError::IdempotencyConflict)
        ));
    }
}
