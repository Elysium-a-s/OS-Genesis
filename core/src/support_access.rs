//! Owner-approved, short-lived diagnostic access. These tokens are deliberately
//! separate from household credentials and cannot authenticate other routes.

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::ledger::{Ledger, LedgerError};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS support_access (
    access_id TEXT PRIMARY KEY,
    household_id TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    granted_by TEXT NOT NULL,
    issued_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS support_access_household ON support_access(household_id, issued_at);";

const MAX_MINUTES: i64 = 60;

#[derive(Debug, Serialize)]
pub struct IssuedAccess {
    pub access_id: String,
    pub token: String,
    pub expires_at: String,
    pub scope: &'static str,
}

fn stamp(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn fingerprint(token: &[u8]) -> String {
    Sha256::digest(token)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn issue(
    ledger: &Ledger,
    household_id: &str,
    owner_actor_id: &str,
    now: DateTime<Utc>,
) -> Result<IssuedAccess, LedgerError> {
    let access_id = Uuid::new_v4().to_string();
    let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let expires_at = stamp(now + Duration::minutes(MAX_MINUTES));
    ledger.connection().execute(
        "INSERT INTO support_access
         (access_id, household_id, token_hash, granted_by, issued_at, expires_at, revoked_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
        params![
            access_id,
            household_id,
            fingerprint(token.as_bytes()),
            owner_actor_id,
            stamp(now),
            expires_at
        ],
    )?;
    Ok(IssuedAccess {
        access_id,
        token,
        expires_at,
        scope: "diagnostics_read",
    })
}

pub fn valid(
    ledger: &Ledger,
    household_id: &str,
    token: &[u8],
    now: DateTime<Utc>,
) -> Result<bool, LedgerError> {
    let found: Option<i64> = ledger
        .connection()
        .query_row(
            "SELECT 1 FROM support_access WHERE household_id = ?1 AND token_hash = ?2
         AND revoked_at IS NULL AND expires_at > ?3",
            params![household_id, fingerprint(token), stamp(now)],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

pub fn revoke(
    ledger: &Ledger,
    household_id: &str,
    access_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, LedgerError> {
    Ok(ledger.connection().execute(
        "UPDATE support_access SET revoked_at = ?3 WHERE household_id = ?1
         AND access_id = ?2 AND revoked_at IS NULL",
        params![household_id, access_id, stamp(now)],
    )? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consent_is_scoped_expires_and_can_be_revoked() {
        let ledger = Ledger::in_memory().unwrap();
        let now = Utc::now();
        let issued = issue(&ledger, "home-a", "owner", now).unwrap();
        assert!(valid(&ledger, "home-a", issued.token.as_bytes(), now).unwrap());
        assert!(!valid(&ledger, "home-b", issued.token.as_bytes(), now).unwrap());
        assert!(!valid(
            &ledger,
            "home-a",
            issued.token.as_bytes(),
            now + Duration::minutes(61)
        )
        .unwrap());
        assert!(revoke(&ledger, "home-a", &issued.access_id, now).unwrap());
        assert!(!valid(&ledger, "home-a", issued.token.as_bytes(), now).unwrap());
    }
}
