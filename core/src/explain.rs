//! Why a device is in its state, and what happened around it (ELYSIUM-459).
//!
//! Every power change Home Assistant reports is kept with how Genesis
//! classified its origin and what the HA context says about who started it.
//! An explanation is backed either by a ledger record (the command whose
//! confirmation carries the same HA context, and the plan run, rule fire,
//! timed access or voice request behind it) or by the HA context of an
//! external change. Everything else is reported as unknown with the reason;
//! Genesis never guesses a cause.

use std::cmp::Reverse;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;

use crate::{
    ha::{Availability, ChangeInitiator, Device, LinkState, LinkStatus},
    ledger::{Ledger, LedgerError, Snapshot, Status},
    rule_plan::Plan,
};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS state_observations (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    household_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    physical_id TEXT,
    old_value INTEGER,
    new_value INTEGER NOT NULL,
    origin TEXT NOT NULL CHECK (origin IN ('genesis_command', 'external', 'unclassified')),
    initiator TEXT NOT NULL,
    context_id TEXT,
    received_at TEXT NOT NULL
  );
  CREATE INDEX IF NOT EXISTS state_observations_by_device
    ON state_observations(household_id, device_id, sequence);
  CREATE INDEX IF NOT EXISTS state_observations_by_physical
    ON state_observations(household_id, physical_id, sequence);
  CREATE INDEX IF NOT EXISTS state_observations_by_time
    ON state_observations(household_id, received_at);";

/// Observations older than this are dropped; the ledger keeps the commands.
const RETENTION_DAYS: i64 = 30;
pub const TIMELINE_DEFAULT: usize = 50;
pub const TIMELINE_LIMIT: usize = 200;

/// One power change as Home Assistant reported it.
pub struct Observation<'a> {
    pub household_id: &'a str,
    pub device_id: &'a str,
    pub physical_id: Option<&'a str>,
    pub old_value: Option<bool>,
    pub new_value: bool,
    /// `genesis_command`, `external` or `unclassified` (see `rule_trigger::classify_origin`).
    pub origin: &'static str,
    pub initiator: ChangeInitiator,
    pub context_id: Option<&'a str>,
}

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn record(
    ledger: &Ledger,
    observation: &Observation<'_>,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    ledger.connection().execute(
        "INSERT INTO state_observations
           (household_id, device_id, physical_id, old_value, new_value, origin, initiator, context_id, received_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            observation.household_id,
            observation.device_id,
            observation.physical_id,
            observation.old_value.map(i64::from),
            i64::from(observation.new_value),
            observation.origin,
            observation.initiator.as_str(),
            observation.context_id,
            stamp(now)
        ],
    )?;
    ledger.connection().execute(
        "DELETE FROM state_observations WHERE household_id = ?1 AND received_at < ?2",
        params![
            observation.household_id,
            stamp(now - Duration::days(RETENTION_DAYS))
        ],
    )?;
    Ok(())
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Cause {
    /// A Genesis command whose HA confirmation carries the change's context.
    Command {
        command_id: String,
        at: String,
        actor_type: String,
        actor_id: String,
        /// `voice`, `plan_run`, `rule`, `compensation`, `timed_access` or `direct`.
        via: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        plan_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        revision: Option<u64>,
        /// The trigger occurrence that started the run.
        #[serde(skip_serializing_if = "Option::is_none")]
        trigger: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        decision_id: Option<String>,
    },
    /// A change Genesis did not cause, with what the HA context says.
    External {
        at: String,
        initiator: ChangeInitiator,
    },
    Unknown {
        reason: &'static str,
    },
}

#[derive(Clone, Debug, Serialize)]
pub struct Explanation {
    pub device_id: String,
    pub power: Option<bool>,
    pub availability: Availability,
    pub cause: Cause,
    /// One sentence a panel or the voice assistant can say.
    pub summary: String,
    pub recent: Vec<TimelineEntry>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TimelineEntry {
    pub at: String,
    /// `state_change`, `command`, `plan_run`, `rule_fire`, `incident` or `ha_outage`.
    pub kind: &'static str,
    pub device_ids: Vec<String>,
    pub summary: String,
    /// The command, run or incident this entry is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// What the owner should do, for incidents and outages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommendation: Option<&'static str>,
}

struct Observed {
    device_id: String,
    new_value: bool,
    origin: String,
    initiator: ChangeInitiator,
    context_id: Option<String>,
    received_at: String,
}

fn observed_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Observed> {
    Ok(Observed {
        device_id: row.get(0)?,
        new_value: row.get::<_, i64>(1)? != 0,
        origin: row.get(2)?,
        initiator: ChangeInitiator::parse(&row.get::<_, String>(3)?),
        context_id: row.get(4)?,
        received_at: row.get(5)?,
    })
}

const OBSERVATION_COLUMNS: &str =
    "device_id, new_value, origin, initiator, context_id, received_at";

fn observations(
    ledger: &Ledger,
    household_id: &str,
    target: Option<(&str, Option<&str>)>,
    limit: usize,
) -> Result<Vec<Observed>, LedgerError> {
    let rows = match target {
        Some((device_id, physical_id)) => {
            let mut statement = ledger.connection().prepare(&format!(
                "SELECT {OBSERVATION_COLUMNS} FROM state_observations
                 WHERE household_id = ?1 AND (device_id = ?2 OR (?3 IS NOT NULL AND physical_id = ?3))
                 ORDER BY sequence DESC LIMIT ?4"
            ))?;
            let rows = statement
                .query_map(
                    params![household_id, device_id, physical_id, limit as i64],
                    observed_row,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        }
        None => {
            let mut statement = ledger.connection().prepare(&format!(
                "SELECT {OBSERVATION_COLUMNS} FROM state_observations
                 WHERE household_id = ?1 ORDER BY sequence DESC LIMIT ?2"
            ))?;
            let rows = statement
                .query_map(params![household_id, limit as i64], observed_row)?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        }
    };
    Ok(rows)
}

/// The command whose confirmation evidence is this HA context.
fn command_for_context(
    ledger: &Ledger,
    household_id: &str,
    context_id: &str,
) -> Result<Option<Snapshot>, LedgerError> {
    let json: Option<String> = ledger
        .connection()
        .query_row(
            "SELECT c.snapshot_json FROM command_events e JOIN commands c ON c.command_id = e.command_id
             WHERE c.household_id = ?1 AND json_extract(e.event_json, '$.evidence.reference') = ?2
             ORDER BY e.sequence DESC LIMIT 1",
            params![household_id, context_id],
            |row| row.get(0),
        )
        .optional()?;
    json.map(|json| serde_json::from_str(&json).map_err(LedgerError::from))
        .transpose()
}

fn command_cause(ledger: &Ledger, snapshot: &Snapshot, at: &str) -> Result<Cause, LedgerError> {
    let command_id = &snapshot.request.command_id;
    let connection = ledger.connection();
    let mut via = "direct";
    let mut run_id = None;
    let mut plan_id = None;
    let mut revision = None;
    let mut trigger = None;
    let decision_id: Option<String> = connection
        .query_row(
            "SELECT decision_id FROM grant_commands WHERE command_id = ?1 LIMIT 1",
            [command_id],
            |row| row.get(0),
        )
        .optional()?;
    if decision_id.is_some() {
        via = "timed_access";
    } else if connection
        .query_row(
            "SELECT 1 FROM voice_commands WHERE command_id = ?1",
            [command_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some()
    {
        via = "voice";
    } else if let Some((plan, rev)) = connection
        .query_row(
            "SELECT plan_id, revision FROM plan_runs WHERE run_id = ?1",
            [&snapshot.request.correlation_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?
    {
        run_id = Some(snapshot.request.correlation_id.clone());
        plan_id = Some(plan);
        revision = Some(rev as u64);
        via = "plan_run";
        trigger = connection
            .query_row(
                "SELECT occurrence_key FROM rule_fire_outcomes WHERE run_id = ?1 LIMIT 1",
                [&snapshot.request.correlation_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if trigger.is_some() {
            via = "rule";
        }
        if connection
            .query_row(
                "SELECT 1 FROM plan_run_actions WHERE command_id = ?1 AND kind = 'compensation'",
                [command_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .is_some()
        {
            via = "compensation";
        }
    }
    Ok(Cause::Command {
        command_id: command_id.clone(),
        at: at.to_owned(),
        actor_type: enum_text(&snapshot.request.actor.actor_type),
        actor_id: snapshot.request.actor.actor_id.clone(),
        via,
        run_id,
        plan_id,
        revision,
        trigger,
        decision_id,
    })
}

fn enum_text<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn word(power: bool) -> &'static str {
    if power {
        "on"
    } else {
        "off"
    }
}

fn summary(cause: &Cause, power: Option<bool>) -> String {
    let state = power.map(word).unwrap_or("in its state");
    match cause {
        Cause::Command {
            actor_id,
            via,
            plan_id,
            revision,
            decision_id,
            ..
        } => match *via {
            "rule" => format!(
                "Turned {state} by the approved rule {} (revision {}).",
                plan_id.as_deref().unwrap_or("?"),
                revision.unwrap_or_default()
            ),
            "plan_run" => format!(
                "Turned {state} by a run of plan {} started by {actor_id}.",
                plan_id.as_deref().unwrap_or("?")
            ),
            "compensation" => format!(
                "Turned {state} when Genesis undid a step of plan {} after a later step failed.",
                plan_id.as_deref().unwrap_or("?")
            ),
            "timed_access" => format!(
                "Turned {state} by Genesis for the timed access {}.",
                decision_id.as_deref().unwrap_or("?")
            ),
            "voice" => format!("Turned {state} by a voice command from {actor_id}."),
            _ => format!("Turned {state} by a Genesis command from {actor_id}."),
        },
        Cause::External { initiator, .. } => match initiator {
            ChangeInitiator::HaUser => format!(
                "Turned {state} by a person in Home Assistant (app or dashboard), not by Genesis."
            ),
            ChangeInitiator::HaAutomation => format!(
                "Turned {state} by a Home Assistant automation or script, not by Genesis."
            ),
            ChangeInitiator::DeviceOrIntegration => format!(
                "Turned {state} at the device itself or by its integration; Home Assistant names no person or automation."
            ),
            ChangeInitiator::Unknown => format!(
                "Turned {state} outside Genesis; Home Assistant did not say by whom."
            ),
        },
        Cause::Unknown { reason } => match *reason {
            "state_unknown" => {
                "Home Assistant does not report a usable state for this device right now.".into()
            }
            "no_recorded_change" => format!(
                "The cause is not known: Genesis has seen no change of this device since it started recording, so it is {state} as Home Assistant reported it."
            ),
            "state_not_observed" => format!(
                "The cause is not known: the device is {state}, but the last change Genesis saw set it otherwise."
            ),
            "unresolved_command" => format!(
                "The cause is not known: the device turned {state} while a Genesis command to it had no confirmed result, so it may have been that command or something else."
            ),
            _ => "The cause is not known.".into(),
        },
    }
}

/// Why `device` is in its current state.
pub fn explain(
    ledger: &Ledger,
    household_id: &str,
    device: &Device,
    physical_id: Option<&str>,
    recent: usize,
) -> Result<Explanation, LedgerError> {
    let target = Some((device.device_id.as_str(), physical_id));
    let cause = if device.availability != Availability::Online || device.power.is_none() {
        Cause::Unknown {
            reason: "state_unknown",
        }
    } else {
        match observations(ledger, household_id, target, 1)?
            .into_iter()
            .next()
        {
            None => Cause::Unknown {
                reason: "no_recorded_change",
            },
            Some(last) if Some(last.new_value) != device.power => Cause::Unknown {
                reason: "state_not_observed",
            },
            Some(last) => match last.origin.as_str() {
                "genesis_command" => {
                    match last
                        .context_id
                        .as_deref()
                        .map(|context| command_for_context(ledger, household_id, context))
                        .transpose()?
                        .flatten()
                    {
                        Some(snapshot) => command_cause(ledger, &snapshot, &last.received_at)?,
                        None => Cause::Unknown {
                            reason: "command_not_found",
                        },
                    }
                }
                "external" => Cause::External {
                    at: last.received_at,
                    initiator: last.initiator,
                },
                _ => Cause::Unknown {
                    reason: "unresolved_command",
                },
            },
        }
    };
    Ok(Explanation {
        device_id: device.device_id.clone(),
        power: device.power,
        availability: device.availability.clone(),
        summary: summary(&cause, device.power),
        cause,
        recent: timeline(ledger, household_id, target, None, &[], recent)?,
    })
}

fn plan_devices(plan_json: &str) -> Vec<String> {
    serde_json::from_str::<Plan>(plan_json)
        .map(|plan| plan.steps.into_iter().map(|step| step.device_id).collect())
        .unwrap_or_default()
}

fn touches(device_ids: &[String], target: Option<(&str, Option<&str>)>) -> bool {
    match target {
        None => true,
        Some((device_id, physical_id)) => device_ids
            .iter()
            .any(|id| id == device_id || Some(id.as_str()) == physical_id),
    }
}

fn plan_recommendation(reason: &str) -> &'static str {
    match reason {
        "interrupted" => "Genesis restarted while this run was sending commands. Check the listed devices in Home Assistant, then resolve the incident.",
        "step_result_unverified" => "Home Assistant did not confirm a step's result. Check the listed devices, then resolve the incident.",
        "compensation_failed" | "compensation_unverified" => "Undoing an earlier step was not confirmed. Check the listed devices and set them by hand if needed, then resolve the incident.",
        "executor_error" => "The run stopped on an internal error. Check the listed devices and the Genesis log, then resolve the incident.",
        reason if reason.starts_with("compensation_unsafe:") => "Genesis did not undo an earlier step, because the device was changed by someone else or its state could not be proven. Check the listed devices and set them by hand if needed, then resolve the incident.",
        _ => "Check the listed devices, then resolve the incident.",
    }
}

fn grant_recommendation(kind: &str) -> &'static str {
    match kind {
        "relock_uncertain" => "Genesis could not confirm that the device was locked again after timed access. It keeps retrying within its limit; check the device if this stays open.",
        "relock_exhausted" => "Genesis stopped retrying to lock the device again after timed access. Check the device and set it by hand.",
        _ => "Check the device of this timed access.",
    }
}

const OUTAGE_RECOMMENDATION: &str = "Check that Home Assistant is running and reachable. Meanwhile Genesis sends nothing and never replays a command later; commands during the outage end failed or unknown, and device states are the last known ones.";

/// What happened, newest first: observed changes, commands, plan runs, rule
/// fires, incidents with the affected devices and a recommendation, and a
/// current Home Assistant outage.
pub fn timeline(
    ledger: &Ledger,
    household_id: &str,
    target: Option<(&str, Option<&str>)>,
    link: Option<&LinkStatus>,
    devices: &[Device],
    limit: usize,
) -> Result<Vec<TimelineEntry>, LedgerError> {
    let limit = limit.clamp(1, TIMELINE_LIMIT);
    let connection = ledger.connection();
    let mut entries = Vec::new();

    for observed in observations(ledger, household_id, target, limit)? {
        let who = match observed.origin.as_str() {
            "genesis_command" => "by a Genesis command",
            "external" => match observed.initiator {
                ChangeInitiator::HaUser => "by a person in Home Assistant",
                ChangeInitiator::HaAutomation => "by a Home Assistant automation",
                ChangeInitiator::DeviceOrIntegration => "at the device or by its integration",
                ChangeInitiator::Unknown => "outside Genesis",
            },
            _ => "while a Genesis command was unresolved (cause not known)",
        };
        entries.push(TimelineEntry {
            at: observed.received_at,
            kind: "state_change",
            device_ids: vec![observed.device_id],
            summary: format!("Turned {} {who}.", word(observed.new_value)),
            reference: observed.context_id,
            status: Some(observed.origin),
            recommendation: None,
        });
    }

    let mut statement = connection.prepare(
        "SELECT c.snapshot_json,
                (SELECT json_extract(e.event_json, '$.at') FROM command_events e
                  WHERE e.command_id = c.command_id ORDER BY e.sequence LIMIT 1)
         FROM commands c
         WHERE c.household_id = ?1
           AND (?2 IS NULL OR json_extract(c.snapshot_json, '$.request.device_id') IN (?2, ?3))
         ORDER BY c.rowid DESC LIMIT ?4",
    )?;
    let commands = statement
        .query_map(
            params![
                household_id,
                target.map(|(device_id, _)| device_id),
                target.and_then(|(_, physical_id)| physical_id),
                limit as i64
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    for (json, accepted_at) in commands {
        let snapshot: Snapshot = serde_json::from_str(&json)?;
        let value = snapshot
            .request
            .value
            .as_bool()
            .map(word)
            .unwrap_or("a value");
        let status = enum_text(&snapshot.status);
        let reason = snapshot
            .reason
            .as_deref()
            .map(|reason| format!(" ({reason})"))
            .unwrap_or_default();
        let outcome = match snapshot.status {
            Status::DeviceConfirmed => "confirmed by the device".to_owned(),
            Status::ProviderConfirmed => {
                "accepted by Home Assistant, not confirmed by the device".to_owned()
            }
            Status::Unknown => format!("result not known{reason}"),
            Status::Failed => format!("not executed{reason}"),
            Status::Accepted | Status::Sent => "waiting for a result".to_owned(),
        };
        entries.push(TimelineEntry {
            at: accepted_at.unwrap_or(snapshot.status_changed_at.clone()),
            kind: "command",
            device_ids: vec![snapshot.request.device_id.clone()],
            summary: format!(
                "Command to turn {value} from {}: {outcome}.",
                snapshot.request.actor.actor_id
            ),
            reference: Some(snapshot.request.command_id.clone()),
            status: Some(status),
            recommendation: None,
        });
    }

    let mut statement = connection.prepare(
        "SELECT run_id, plan_id, revision, state, created_at, plan_json FROM plan_runs
         WHERE household_id = ?1 ORDER BY created_at DESC, run_id LIMIT ?2",
    )?;
    let runs = statement
        .query_map(params![household_id, TIMELINE_LIMIT as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut run_devices = std::collections::BTreeMap::new();
    for (run_id, plan_id, revision, state, created_at, plan_json) in runs {
        let device_ids = plan_devices(&plan_json);
        run_devices.insert(run_id.clone(), device_ids.clone());
        if !touches(&device_ids, target) {
            continue;
        }
        entries.push(TimelineEntry {
            at: created_at,
            kind: "plan_run",
            device_ids,
            summary: format!("Run of plan {plan_id} (revision {revision}) ended {state}."),
            reference: Some(run_id),
            status: Some(state),
            recommendation: None,
        });
    }

    let mut statement = connection.prepare(
        "SELECT f.plan_id, f.revision, f.occurrence_key, f.claimed_at, o.outcome, o.run_id, a.plan_json
         FROM rule_fires f
         LEFT JOIN rule_fire_outcomes o
           ON o.household_id = f.household_id AND o.plan_id = f.plan_id
          AND o.revision = f.revision AND o.occurrence_key = f.occurrence_key
         LEFT JOIN approved_plans a
           ON a.household_id = f.household_id AND a.plan_id = f.plan_id AND a.revision = f.revision
         WHERE f.household_id = ?1 ORDER BY f.claimed_at DESC LIMIT ?2",
    )?;
    let fires = statement
        .query_map(params![household_id, limit as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (plan_id, revision, occurrence, claimed_at, outcome, run_id, plan_json) in fires {
        let device_ids = plan_json.as_deref().map(plan_devices).unwrap_or_default();
        if target.is_some() && !touches(&device_ids, target) {
            continue;
        }
        let outcome = outcome.unwrap_or_else(|| "pending".to_owned());
        let what = match outcome.strip_prefix("skipped:") {
            Some(reason) => format!("not run ({reason})"),
            None if outcome == "run" => "ran".to_owned(),
            None => "waiting for the executor".to_owned(),
        };
        entries.push(TimelineEntry {
            at: claimed_at,
            kind: "rule_fire",
            device_ids,
            summary: format!(
                "Trigger {occurrence} of rule {plan_id} (revision {revision}) {what}."
            ),
            reference: run_id,
            status: Some(outcome),
            recommendation: None,
        });
    }

    let mut statement = connection.prepare(
        "SELECT incident_id, run_id, reason, at, resolved_at FROM plan_run_incidents
         WHERE household_id = ?1 ORDER BY at DESC LIMIT ?2",
    )?;
    let incidents = statement
        .query_map(params![household_id, limit as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (incident_id, run_id, reason, at, resolved_at) in incidents {
        let device_ids = run_devices.get(&run_id).cloned().unwrap_or_default();
        if !touches(&device_ids, target) {
            continue;
        }
        let resolved = resolved_at.is_some();
        entries.push(TimelineEntry {
            at,
            kind: "incident",
            device_ids,
            summary: format!(
                "Plan run {run_id} ended without proof of the device state ({reason}){}.",
                if resolved {
                    "; resolved by the owner"
                } else {
                    ""
                }
            ),
            reference: Some(incident_id),
            status: Some(if resolved { "resolved" } else { "open" }.to_owned()),
            recommendation: (!resolved).then(|| plan_recommendation(&reason)),
        });
    }

    let mut statement = connection.prepare(
        "SELECT i.incident_id, i.kind, i.detail, i.at, i.resolved_at, g.device_id
         FROM incidents i JOIN access_grants g ON g.decision_id = i.decision_id
         WHERE g.household_id = ?1 ORDER BY i.at DESC LIMIT ?2",
    )?;
    let incidents = statement
        .query_map(params![household_id, limit as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (incident_id, kind, detail, at, resolved_at, device_id) in incidents {
        let device_ids = vec![device_id];
        if !touches(&device_ids, target) {
            continue;
        }
        let resolved = resolved_at.is_some();
        entries.push(TimelineEntry {
            at,
            kind: "incident",
            device_ids,
            summary: format!("Timed access incident {kind}: {detail}."),
            reference: Some(incident_id),
            status: Some(if resolved { "resolved" } else { "open" }.to_owned()),
            recommendation: (!resolved).then(|| grant_recommendation(&kind)),
        });
    }

    if let Some(link) = link.filter(|link| link.state == LinkState::Disconnected) {
        let device_ids: Vec<String> = devices
            .iter()
            .map(|device| device.device_id.clone())
            .filter(|id| target.is_none() || touches(std::slice::from_ref(id), target))
            .take(50)
            .collect();
        if target.is_none() || !device_ids.is_empty() {
            entries.push(TimelineEntry {
                at: link.since.clone(),
                kind: "ha_outage",
                summary: format!(
                    "Home Assistant is unreachable; {} device(s) show their last known state.",
                    devices.len()
                ),
                device_ids,
                reference: None,
                status: Some("open".to_owned()),
                recommendation: Some(OUTAGE_RECOMMENDATION),
            });
        }
    }

    // Timestamps come with and without fractions; order by the instant.
    entries.sort_by_key(|entry| {
        Reverse(
            DateTime::parse_from_rfc3339(&entry.at)
                .map(|time| time.with_timezone(&Utc))
                .unwrap_or(DateTime::<Utc>::MIN_UTC),
        )
    });
    entries.truncate(limit);
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ha::StateSource,
        ledger::{Actor, ActorType, CommandRequest, Evidence, EvidenceKind},
    };

    const HOME: &str = "home";

    fn light(power: Option<bool>, availability: Availability) -> Device {
        Device {
            device_id: "ha:light.hall".into(),
            provider: "home_assistant",
            provider_device_ref: "light.hall".into(),
            name: "Hall".into(),
            capability_id: "power",
            capability_type: "switch",
            writable: true,
            power,
            observed_at: None,
            received_at: "2026-12-06T10:00:00Z".into(),
            state_source: StateSource::HaEvent,
            availability,
        }
    }

    fn owner() -> Actor {
        Actor {
            actor_type: ActorType::User,
            actor_id: "pilot-owner".into(),
        }
    }

    /// A command to turn the hall light on, settled with `status`; a
    /// device-confirmed one carries `context` as its HA evidence.
    fn command(ledger: &mut Ledger, id: &str, correlation: &str, status: Status, context: &str) {
        ledger
            .accept(CommandRequest {
                household_id: HOME.into(),
                command_id: id.into(),
                device_id: "ha:light.hall".into(),
                capability_id: "power".into(),
                value: serde_json::Value::Bool(true),
                actor: owner(),
                idempotency_key: format!("key:{id}"),
                correlation_id: correlation.into(),
            })
            .unwrap();
        ledger
            .transition(id, Status::Sent, owner(), None, None)
            .unwrap();
        let (evidence, reason) = match status {
            Status::DeviceConfirmed => (
                Some(Evidence {
                    kind: EvidenceKind::DeviceObservation,
                    reference: context.into(),
                    at: "2026-12-06T10:00:01.000Z".into(),
                }),
                None,
            ),
            Status::Unknown => (None, Some("result_unverified".into())),
            _ => (None, None),
        };
        ledger
            .transition(id, status, owner(), evidence, reason)
            .unwrap();
    }

    fn observe(
        ledger: &Ledger,
        origin: &'static str,
        initiator: ChangeInitiator,
        context: &str,
        value: bool,
    ) {
        record(
            ledger,
            &Observation {
                household_id: HOME,
                device_id: "ha:light.hall",
                physical_id: None,
                old_value: Some(!value),
                new_value: value,
                origin,
                initiator,
                context_id: Some(context),
            },
            Utc::now(),
        )
        .unwrap();
    }

    fn explained(ledger: &Ledger, power: Option<bool>) -> Explanation {
        explain(ledger, HOME, &light(power, Availability::Online), None, 10).unwrap()
    }

    #[test]
    fn a_known_command_is_named_with_its_actor_and_proof() {
        let mut ledger = Ledger::open(":memory:").unwrap();
        command(
            &mut ledger,
            "cmd:one",
            "corr:one",
            Status::DeviceConfirmed,
            "ctx-cmd",
        );
        observe(
            &ledger,
            "genesis_command",
            ChangeInitiator::HaUser,
            "ctx-cmd",
            true,
        );
        let explanation = explained(&ledger, Some(true));
        match &explanation.cause {
            Cause::Command {
                command_id,
                actor_id,
                via,
                ..
            } => {
                assert_eq!(command_id, "cmd:one");
                assert_eq!(actor_id, "pilot-owner");
                assert_eq!(*via, "direct");
            }
            other => panic!("unexpected cause {other:?}"),
        }
        assert_eq!(
            explanation.summary,
            "Turned on by a Genesis command from pilot-owner."
        );
        assert!(explanation
            .recent
            .iter()
            .any(|entry| entry.kind == "command"
                && entry.status.as_deref() == Some("device_confirmed")));
    }

    #[test]
    fn a_rule_run_names_the_rule_and_its_revision() {
        let mut ledger = Ledger::open(":memory:").unwrap();
        let mut plan: Plan = serde_json::from_str(include_str!(
            "../../contracts/rules/v1/examples/light-manual.json"
        ))
        .unwrap();
        plan.household_id = HOME.into();
        plan.steps[0].device_id = "ha:light.hall".into();
        crate::plan_run::start(&ledger, "fire:abc", &plan).unwrap();
        let fire = crate::rule_trigger::Fire {
            household_id: HOME.into(),
            plan_id: plan.plan_id.clone(),
            revision: 1,
            occurrence_key: "at:2026-12-06T20:00:00Z".into(),
            claimed_at: "2026-12-06T20:00:00Z".into(),
        };
        crate::plan_run::record_fire_outcome(&ledger, &fire, "run", Some("fire:abc")).unwrap();
        command(
            &mut ledger,
            "cmd:rule",
            "fire:abc",
            Status::DeviceConfirmed,
            "ctx-rule",
        );
        observe(
            &ledger,
            "genesis_command",
            ChangeInitiator::HaUser,
            "ctx-rule",
            true,
        );
        let explanation = explained(&ledger, Some(true));
        match &explanation.cause {
            Cause::Command {
                via,
                plan_id,
                trigger,
                ..
            } => {
                assert_eq!(*via, "rule");
                assert_eq!(plan_id.as_deref(), Some("plan:living-light"));
                assert_eq!(trigger.as_deref(), Some("at:2026-12-06T20:00:00Z"));
            }
            other => panic!("unexpected cause {other:?}"),
        }
        assert_eq!(
            explanation.summary,
            "Turned on by the approved rule plan:living-light (revision 1)."
        );
    }

    #[test]
    fn an_external_change_says_who_according_to_home_assistant() {
        let ledger = Ledger::open(":memory:").unwrap();
        for (initiator, expected) in [
            (ChangeInitiator::HaUser, "a person in Home Assistant"),
            (ChangeInitiator::HaAutomation, "a Home Assistant automation"),
            (ChangeInitiator::DeviceOrIntegration, "at the device itself"),
        ] {
            observe(&ledger, "external", initiator, "ctx-ext", true);
            let explanation = explained(&ledger, Some(true));
            assert!(matches!(
                explanation.cause,
                Cause::External { initiator: found, .. } if found == initiator
            ));
            assert!(
                explanation.summary.contains(expected),
                "{}",
                explanation.summary
            );
            assert!(
                explanation.summary.contains("not by Genesis")
                    || initiator == ChangeInitiator::DeviceOrIntegration
            );
        }
    }

    #[test]
    fn an_uncertain_result_is_never_presented_as_the_cause() {
        let mut ledger = Ledger::open(":memory:").unwrap();
        command(
            &mut ledger,
            "cmd:unsure",
            "corr:unsure",
            Status::Unknown,
            "",
        );
        // The light came on while that command had no result: the listener
        // classified it as unclassified, not as Genesis's own change.
        observe(
            &ledger,
            "unclassified",
            ChangeInitiator::DeviceOrIntegration,
            "ctx-x",
            true,
        );
        let explanation = explained(&ledger, Some(true));
        assert!(matches!(
            explanation.cause,
            Cause::Unknown {
                reason: "unresolved_command"
            }
        ));
        assert!(explanation.summary.starts_with("The cause is not known"));
        let command = explanation
            .recent
            .iter()
            .find(|entry| entry.kind == "command")
            .unwrap();
        assert_eq!(command.status.as_deref(), Some("unknown"));
        assert!(command
            .summary
            .contains("result not known (result_unverified)"));
    }

    #[test]
    fn a_missing_or_contradicting_record_is_admitted() {
        let ledger = Ledger::open(":memory:").unwrap();
        assert!(matches!(
            explained(&ledger, Some(true)).cause,
            Cause::Unknown {
                reason: "no_recorded_change"
            }
        ));
        observe(
            &ledger,
            "external",
            ChangeInitiator::HaUser,
            "ctx-off",
            false,
        );
        assert!(matches!(
            explained(&ledger, Some(true)).cause,
            Cause::Unknown {
                reason: "state_not_observed"
            }
        ));
        let offline =
            explain(&ledger, HOME, &light(None, Availability::Offline), None, 10).unwrap();
        assert!(matches!(
            offline.cause,
            Cause::Unknown {
                reason: "state_unknown"
            }
        ));
    }

    #[test]
    fn incidents_and_outages_list_what_is_affected_and_what_to_do() {
        let ledger = Ledger::open(":memory:").unwrap();
        let mut plan: Plan = serde_json::from_str(include_str!(
            "../../contracts/rules/v1/examples/light-manual.json"
        ))
        .unwrap();
        plan.household_id = HOME.into();
        plan.steps[0].device_id = "ha:light.hall".into();
        crate::plan_run::start(&ledger, "run:one", &plan).unwrap();
        crate::plan_run::open_incident(
            &ledger,
            HOME,
            "run:one",
            "compensation_unsafe:foreign_change",
        )
        .unwrap();
        let link = LinkStatus {
            state: LinkState::Disconnected,
            since: "2026-12-06T11:00:00Z".into(),
            last_inventory_at: None,
            last_inventory_devices: 0,
            last_error: Some("connection"),
        };
        let devices = [light(Some(true), Availability::Offline)];
        let entries = timeline(&ledger, HOME, None, Some(&link), &devices, 50).unwrap();
        let incident = entries
            .iter()
            .find(|entry| entry.kind == "incident")
            .unwrap();
        assert_eq!(incident.device_ids, ["ha:light.hall"]);
        assert_eq!(incident.status.as_deref(), Some("open"));
        assert!(incident
            .recommendation
            .unwrap()
            .contains("changed by someone else"));
        let outage = entries
            .iter()
            .find(|entry| entry.kind == "ha_outage")
            .unwrap();
        assert_eq!(outage.device_ids, ["ha:light.hall"]);
        assert!(outage.recommendation.unwrap().contains("never replays"));

        // Resolved incidents stay in the history without a call to action.
        crate::plan_run::resolve_incident(&ledger, HOME, "plan_run_uncertain:run:one").unwrap();
        let entries =
            timeline(&ledger, HOME, Some(("ha:light.hall", None)), None, &[], 50).unwrap();
        let incident = entries
            .iter()
            .find(|entry| entry.kind == "incident")
            .unwrap();
        assert_eq!(incident.status.as_deref(), Some("resolved"));
        assert!(incident.recommendation.is_none());
        // Another device's history does not show it.
        assert!(
            timeline(&ledger, HOME, Some(("ha:light.other", None)), None, &[], 50)
                .unwrap()
                .iter()
                .all(|entry| entry.kind != "incident")
        );
    }

    #[test]
    fn the_timeline_is_ordered_by_instant_and_bounded() {
        let mut ledger = Ledger::open(":memory:").unwrap();
        command(
            &mut ledger,
            "cmd:one",
            "corr:one",
            Status::DeviceConfirmed,
            "ctx-1",
        );
        observe(
            &ledger,
            "genesis_command",
            ChangeInitiator::HaUser,
            "ctx-1",
            true,
        );
        let entries = timeline(&ledger, HOME, None, None, &[], 50).unwrap();
        let instants: Vec<_> = entries
            .iter()
            .map(|entry| DateTime::parse_from_rfc3339(&entry.at).unwrap())
            .collect();
        assert!(instants.windows(2).all(|pair| pair[0] >= pair[1]));
        assert_eq!(
            timeline(&ledger, HOME, None, None, &[], 1).unwrap().len(),
            1
        );
    }

    #[test]
    fn old_observations_are_dropped() {
        let ledger = Ledger::open(":memory:").unwrap();
        let old = Utc::now() - Duration::days(RETENTION_DAYS + 1);
        record(
            &ledger,
            &Observation {
                household_id: HOME,
                device_id: "ha:light.hall",
                physical_id: None,
                old_value: None,
                new_value: true,
                origin: "external",
                initiator: ChangeInitiator::Unknown,
                context_id: None,
            },
            old,
        )
        .unwrap();
        observe(
            &ledger,
            "external",
            ChangeInitiator::HaUser,
            "ctx-new",
            true,
        );
        assert_eq!(observations(&ledger, HOME, None, 10).unwrap().len(), 1);
    }
}
