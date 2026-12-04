//! Explicitly claimed, evidence-backed suggestions. Claiming a suggestion
//! never creates a command, modifies an incident, or contacts a provider.

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::params;
use serde::Serialize;

use crate::{
    alerts,
    ha::{LinkState, LinkStatus},
    ledger::{Ledger, LedgerError},
};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS proactive_claims (
    household_id TEXT NOT NULL,
    reason_code TEXT NOT NULL,
    occurrence_key TEXT NOT NULL,
    claimed_at TEXT NOT NULL,
    PRIMARY KEY (household_id, reason_code, occurrence_key)
);
CREATE INDEX IF NOT EXISTS proactive_claims_recent
    ON proactive_claims(household_id, reason_code, claimed_at);";

#[derive(Debug, Serialize)]
pub struct Suggestion {
    pub suggestion_id: String,
    pub reason_code: &'static str,
    pub message: &'static str,
    pub source: &'static str,
    pub observed_link_state: LinkState,
    pub link_since: String,
    pub last_error: Option<&'static str>,
    pub last_inventory_at: Option<String>,
    pub action_executed: bool,
}

fn candidate(link: &LinkStatus) -> Option<(&'static str, &'static str)> {
    if link.state != LinkState::Disconnected {
        return None;
    }
    Some(match link.last_error {
        Some("authentication") => (
            "credentials_rejected",
            "Home Assistant odmietol poverenie. Skontroluj platnosť tokenu.",
        ),
        Some("connection") => (
            "hub_unreachable",
            "Genesis sa nevie spojiť s Home Assistantom. Skontroluj hub a lokálnu sieť.",
        ),
        _ => (
            "ha_connection_lost",
            "Spojenie s Home Assistantom sa prerušilo. Skontroluj jeho stav.",
        ),
    })
}

pub fn claim(
    ledger: &Ledger,
    household_id: &str,
    link: &LinkStatus,
    now: DateTime<Utc>,
) -> Result<Option<Suggestion>, LedgerError> {
    if !alerts::suggestions_enabled(ledger, household_id)? {
        return Ok(None);
    }
    let Some((reason_code, message)) = candidate(link) else {
        return Ok(None);
    };
    let cutoff = (now - Duration::hours(24)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let recent: i64 = ledger.connection().query_row(
        "SELECT COUNT(*) FROM proactive_claims
         WHERE household_id = ?1 AND reason_code = ?2 AND claimed_at >= ?3",
        params![household_id, reason_code, cutoff],
        |row| row.get(0),
    )?;
    if recent > 0 {
        return Ok(None);
    }
    let occurrence_key = format!("{}:{}", reason_code, link.since);
    let inserted = ledger.connection().execute(
        "INSERT OR IGNORE INTO proactive_claims
         (household_id, reason_code, occurrence_key, claimed_at) VALUES (?1, ?2, ?3, ?4)",
        params![
            household_id,
            reason_code,
            occurrence_key,
            now.to_rfc3339_opts(SecondsFormat::Secs, true)
        ],
    )?;
    if inserted == 0 {
        return Ok(None);
    }
    Ok(Some(Suggestion {
        suggestion_id: occurrence_key,
        reason_code,
        message,
        source: "home_assistant_link",
        observed_link_state: link.state,
        link_since: link.since.clone(),
        last_error: link.last_error,
        last_inventory_at: link.last_inventory_at.clone(),
        action_executed: false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn disconnected(since: &str) -> LinkStatus {
        LinkStatus {
            state: LinkState::Disconnected,
            since: since.into(),
            last_inventory_at: Some("2026-12-04T09:00:00Z".into()),
            last_inventory_devices: 2,
            last_error: Some("connection"),
        }
    }

    #[test]
    fn same_reason_is_limited_and_opt_out_never_executes() {
        let ledger = Ledger::open(":memory:").unwrap();
        let first = disconnected("2026-12-04T10:00:00Z");
        let now = at("2026-12-04T10:01:00Z");
        let offered = claim(&ledger, "home:one", &first, now).unwrap().unwrap();
        assert_eq!(offered.reason_code, "hub_unreachable");
        assert_eq!(offered.link_since, first.since);
        assert!(!offered.action_executed);
        assert!(claim(&ledger, "home:one", &first, now).unwrap().is_none());
        let later_outage = disconnected("2026-12-04T11:00:00Z");
        assert!(
            claim(&ledger, "home:one", &later_outage, now + Duration::hours(1))
                .unwrap()
                .is_none()
        );
        assert!(claim(
            &ledger,
            "home:one",
            &later_outage,
            now + Duration::hours(25)
        )
        .unwrap()
        .is_some());
        alerts::set_suggestions_enabled(&ledger, "home:one", false).unwrap();
        let next = disconnected("2026-12-06T11:00:00Z");
        assert!(claim(&ledger, "home:one", &next, now + Duration::days(2))
            .unwrap()
            .is_none());
        assert!(ledger.recent("home:one", 10).unwrap().is_empty());
    }
}
