//! Short-lived voice room context. Stores no transcript, audio or raw token.

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{params, OptionalExtension};

use crate::ledger::{Ledger, LedgerError};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS voice_sessions (
    household_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    area_id TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    PRIMARY KEY (household_id, session_id)
);";

const TTL_MINUTES: i64 = 5;

pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

pub fn remember(
    ledger: &Ledger,
    household_id: &str,
    session_id: &str,
    actor_id: &str,
    area_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, LedgerError> {
    if !valid_session_id(session_id) {
        return Err(LedgerError::Invalid("voice session id"));
    }
    let existing: Option<String> = ledger
        .connection()
        .query_row(
            "SELECT actor_id FROM voice_sessions WHERE household_id = ?1 AND session_id = ?2",
            params![household_id, session_id],
            |row| row.get(0),
        )
        .optional()?;
    if existing
        .as_deref()
        .is_some_and(|existing| existing != actor_id)
    {
        return Ok(false);
    }
    ledger.connection().execute(
        "INSERT INTO voice_sessions (household_id, session_id, actor_id, area_id, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(household_id, session_id) DO UPDATE SET
         area_id = excluded.area_id, expires_at = excluded.expires_at",
        params![
            household_id,
            session_id,
            actor_id,
            area_id,
            (now + Duration::minutes(TTL_MINUTES)).to_rfc3339_opts(SecondsFormat::Secs, true)
        ],
    )?;
    Ok(true)
}

pub fn area(
    ledger: &Ledger,
    household_id: &str,
    session_id: &str,
    actor_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<String>, LedgerError> {
    ledger.connection().execute(
        "DELETE FROM voice_sessions WHERE household_id = ?1 AND expires_at <= ?2",
        params![household_id, now.to_rfc3339_opts(SecondsFormat::Secs, true)],
    )?;
    let row: Option<(String, String, String)> = ledger
        .connection()
        .query_row(
            "SELECT actor_id, area_id, expires_at FROM voice_sessions
         WHERE household_id = ?1 AND session_id = ?2",
            params![household_id, session_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((owner, area_id, expires_at)) = row else {
        return Ok(None);
    };
    if owner != actor_id
        || expires_at.as_str() <= now.to_rfc3339_opts(SecondsFormat::Secs, true).as_str()
    {
        return Ok(None);
    }
    Ok(Some(area_id))
}

pub fn forget(
    ledger: &Ledger,
    household_id: &str,
    session_id: &str,
    actor_id: &str,
) -> Result<(), LedgerError> {
    ledger.connection().execute(
        "DELETE FROM voice_sessions WHERE household_id = ?1 AND session_id = ?2 AND actor_id = ?3",
        params![household_id, session_id, actor_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn context_expires_is_actor_bound_and_can_be_forgotten() {
        let ledger = Ledger::open(":memory:").unwrap();
        let start = at("2026-12-04T10:00:00Z");
        assert!(remember(
            &ledger,
            "home:one",
            "session:one",
            "actor:a",
            "ha:living",
            start
        )
        .unwrap());
        assert_eq!(
            area(&ledger, "home:one", "session:one", "actor:a", start)
                .unwrap()
                .as_deref(),
            Some("ha:living")
        );
        assert!(area(&ledger, "home:one", "session:one", "actor:b", start)
            .unwrap()
            .is_none());
        assert!(!remember(
            &ledger,
            "home:one",
            "session:one",
            "actor:b",
            "ha:kitchen",
            start
        )
        .unwrap());
        forget(&ledger, "home:one", "session:one", "actor:b").unwrap();
        assert_eq!(
            area(&ledger, "home:one", "session:one", "actor:a", start)
                .unwrap()
                .as_deref(),
            Some("ha:living")
        );
        forget(&ledger, "home:one", "session:one", "actor:a").unwrap();
        assert!(area(&ledger, "home:one", "session:one", "actor:a", start)
            .unwrap()
            .is_none());
        assert!(remember(
            &ledger,
            "home:one",
            "session:one",
            "actor:a",
            "ha:living",
            start
        )
        .unwrap());
        assert!(area(
            &ledger,
            "home:one",
            "session:one",
            "actor:a",
            start + Duration::minutes(5)
        )
        .unwrap()
        .is_none());
    }
}
