//! Read-only alert feed. A continuing HA outage has one stable occurrence key;
//! critical relock incidents are never folded into that summary.

use rusqlite::{params, OptionalExtension};
use serde::Serialize;

use crate::{
    grant::AccessState,
    ha::{LinkState, LinkStatus},
    ledger::{Ledger, LedgerError},
    plan_run::Incident as PlanIncident,
};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS alert_preferences (
    household_id TEXT PRIMARY KEY,
    proactive_suggestions INTEGER NOT NULL CHECK (proactive_suggestions IN (0, 1))
);";

#[derive(Debug, Serialize)]
pub struct Alert {
    pub alert_id: String,
    pub severity: &'static str,
    pub reason_code: String,
    pub since: String,
    pub decision_id: Option<String>,
    pub message: &'static str,
}

#[derive(Debug, Serialize)]
pub struct AlertFeed {
    pub proactive_suggestions_enabled: bool,
    pub critical: Vec<Alert>,
    pub noncritical: Vec<Alert>,
    pub suggestions: Vec<&'static str>,
}

pub fn suggestions_enabled(ledger: &Ledger, household_id: &str) -> Result<bool, LedgerError> {
    Ok(ledger
        .connection()
        .query_row(
            "SELECT proactive_suggestions FROM alert_preferences WHERE household_id = ?1",
            [household_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(1)
        != 0)
}

pub fn set_suggestions_enabled(
    ledger: &Ledger,
    household_id: &str,
    enabled: bool,
) -> Result<(), LedgerError> {
    ledger.connection().execute(
        "INSERT INTO alert_preferences (household_id, proactive_suggestions)
         VALUES (?1, ?2) ON CONFLICT(household_id) DO UPDATE SET
         proactive_suggestions = excluded.proactive_suggestions",
        params![household_id, enabled as i64],
    )?;
    Ok(())
}

pub fn build(
    link: &LinkStatus,
    grants: &[AccessState],
    plan_incidents: &[PlanIncident],
    proactive: bool,
) -> AlertFeed {
    let mut critical = Vec::new();
    // A plan run without proof of the final state, or with an undo it could
    // not prove safe, is as urgent as an uncertain relock.
    for incident in plan_incidents {
        critical.push(Alert {
            alert_id: incident.incident_id.clone(),
            severity: "critical",
            reason_code: incident.reason.clone(),
            since: incident.at.clone(),
            decision_id: None,
            message: "A plan run ended without proof of the device state.",
        });
    }
    for state in grants {
        for incident in &state.open_incidents {
            critical.push(Alert {
                alert_id: incident.incident_id.clone(),
                severity: "critical",
                reason_code: incident.kind.clone(),
                since: incident.at.clone(),
                decision_id: Some(incident.decision_id.clone()),
                message: "A timed access relock needs immediate attention.",
            });
        }
    }
    critical.sort_by(|left, right| {
        left.since
            .cmp(&right.since)
            .then(left.alert_id.cmp(&right.alert_id))
    });

    let mut noncritical = Vec::new();
    // Suggestions are claimed through POST /v1/voice/suggestions/next. A GET
    // must not repeatedly present the same proactive proposal.
    let suggestions = Vec::new();
    if link.state == LinkState::Disconnected {
        noncritical.push(Alert {
            alert_id: format!("ha-outage:{}", link.since),
            severity: "noncritical",
            reason_code: link.last_error.unwrap_or("disconnected").into(),
            since: link.since.clone(),
            decision_id: None,
            message: "Home Assistant connection is unavailable; repeated retries are one ongoing outage.",
        });
    }
    AlertFeed {
        proactive_suggestions_enabled: proactive,
        critical,
        noncritical,
        suggestions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grant::{Grant, GrantState, Incident};

    fn link() -> LinkStatus {
        LinkStatus {
            state: LinkState::Disconnected,
            since: "2026-12-04T10:00:00Z".into(),
            last_inventory_at: None,
            last_inventory_devices: 0,
            last_error: Some("connection"),
        }
    }

    #[test]
    fn one_outage_remains_stable_and_critical_relock_stays_immediate() {
        let state = AccessState {
            grant: Grant {
                decision_id: "decision:one".into(),
                household_id: "pilot-home".into(),
                device_id: "ha:lock.front".into(),
                capability_id: "power".into(),
                granted_value: true,
                expires_at: "2026-12-04T09:00:00Z".into(),
                state: GrantState::RelockPending,
                unlock_confirmed: true,
                unlock_command_id: "cmd:unlock".into(),
                relock_command_id: Some("cmd:relock".into()),
                updated_at: "2026-12-04T10:00:00Z".into(),
            },
            required_confirmation: "device",
            close_attempts: 1,
            last_confirmed: None,
            open_incidents: vec![Incident {
                incident_id: "relock_uncertain-decision:one".into(),
                decision_id: "decision:one".into(),
                kind: "relock_uncertain".into(),
                detail: "not confirmed".into(),
                at: "2026-12-04T10:00:00Z".into(),
                resolved_at: None,
            }],
        };
        let first = build(&link(), &[state.clone()], &[], true);
        let repeated = build(&link(), &[state], &[], false);
        assert_eq!(first.noncritical.len(), 1);
        assert_eq!(
            first.noncritical[0].alert_id,
            repeated.noncritical[0].alert_id
        );
        assert_eq!(repeated.critical.len(), 1);
        assert_eq!(repeated.critical[0].reason_code, "relock_uncertain");
        assert!(repeated.suggestions.is_empty());
    }

    #[test]
    fn an_uncertain_plan_run_is_a_critical_alert() {
        let incident = PlanIncident {
            incident_id: "plan_run_uncertain:run:one".into(),
            run_id: "run:one".into(),
            reason: "compensation_unsafe:foreign_change".into(),
            at: "2026-12-06T10:00:00Z".into(),
        };
        let feed = build(&link(), &[], &[incident], true);
        assert_eq!(feed.critical.len(), 1);
        assert_eq!(feed.critical[0].alert_id, "plan_run_uncertain:run:one");
        assert_eq!(
            feed.critical[0].reason_code,
            "compensation_unsafe:foreign_change"
        );
    }
}
