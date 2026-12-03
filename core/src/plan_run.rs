//! Durable plan-run reservations. A repeated run ID returns its first result;
//! an interrupted run is unknown and is never sent again automatically.

use chrono::{SecondsFormat, Utc};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;

use crate::{
    ledger::{Ledger, LedgerError, Status},
    rule_plan::Plan,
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
  );";

#[derive(Clone, Debug, Serialize)]
pub struct StepReceipt {
    pub step_id: String,
    pub command_id: String,
    pub outcome: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct RunReceipt {
    pub run_id: String,
    pub household_id: String,
    pub plan_id: String,
    pub revision: u64,
    pub state: String,
    pub steps: Vec<StepReceipt>,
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
    Ok(Some(RunReceipt {
        run_id: run_id.to_owned(),
        household_id,
        plan_id,
        revision: revision as u64,
        state,
        steps,
    }))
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

pub fn finish(ledger: &Ledger, run_id: &str, state: &str) -> Result<RunReceipt, LedgerError> {
    if !matches!(state, "completed" | "failed" | "unknown") {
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

/// On restart, a reserved action may already have reached HA. Never replay it.
pub fn adopt_interrupted(ledger: &Ledger) -> Result<usize, LedgerError> {
    Ok(ledger.connection().execute(
        "UPDATE plan_runs SET state = 'unknown' WHERE state = 'running'",
        [],
    )?)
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
        assert_eq!(old.steps.len(), 1);
        assert_eq!(old.steps[0].command_id, "cmd:one");
        assert!(get(&ledger, "other", "run:one").unwrap().is_none());
        drop(ledger);
        std::fs::remove_file(path).unwrap();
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
