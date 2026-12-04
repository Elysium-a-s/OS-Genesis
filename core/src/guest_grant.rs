//! Narrow guest control grants. Every command checks the current credential
//! and grant while holding the same ledger lock used for revocation.

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;

use crate::ledger::{Ledger, LedgerError};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS guest_grants (
    household_id TEXT NOT NULL,
    credential_id TEXT NOT NULL REFERENCES credentials(credential_id),
    device_id TEXT NOT NULL,
    capability_id TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    granted_by TEXT NOT NULL,
    revoked_at TEXT,
    PRIMARY KEY (household_id, credential_id, device_id, capability_id)
);
CREATE TABLE IF NOT EXISTS guest_grant_audit (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    household_id TEXT NOT NULL,
    credential_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    reason TEXT NOT NULL,
    at TEXT NOT NULL,
    minute_bucket TEXT NOT NULL,
    UNIQUE (household_id, credential_id, device_id, reason, minute_bucket)
);";

#[derive(Debug, Serialize)]
pub struct GrantView {
    pub credential_id: String,
    pub device_id: String,
    pub capability_id: String,
    pub expires_at: String,
    pub revoked_at: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AuditEvent {
    pub credential_id: String,
    pub device_id: String,
    pub reason: String,
    pub at: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Denial {
    Missing,
    Expired,
    Revoked,
    CredentialRevoked,
}

impl Denial {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "scope_missing",
            Self::Expired => "scope_expired",
            Self::Revoked => "scope_revoked",
            Self::CredentialRevoked => "credential_revoked",
        }
    }
}

fn stamp(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn grant(
    ledger: &Ledger,
    household_id: &str,
    credential_id: &str,
    device_id: &str,
    expires_at: DateTime<Utc>,
    granted_by: &str,
    now: DateTime<Utc>,
) -> Result<bool, LedgerError> {
    if expires_at <= now || expires_at > now + Duration::days(7) {
        return Err(LedgerError::Invalid("guest grant expiry"));
    }
    let active_guest: i64 = ledger.connection().query_row(
        "SELECT COUNT(*) FROM credentials WHERE credential_id = ?1
         AND household_id = ?2 AND role = 'guest' AND revoked_at IS NULL",
        params![credential_id, household_id],
        |row| row.get(0),
    )?;
    if active_guest == 0 {
        return Ok(false);
    }
    ledger.connection().execute(
        "INSERT INTO guest_grants
         (household_id, credential_id, device_id, capability_id, expires_at, granted_by, revoked_at)
         VALUES (?1, ?2, ?3, 'power', ?4, ?5, NULL)
         ON CONFLICT(household_id, credential_id, device_id, capability_id) DO UPDATE SET
         expires_at = excluded.expires_at, granted_by = excluded.granted_by, revoked_at = NULL",
        params![
            household_id,
            credential_id,
            device_id,
            stamp(expires_at),
            granted_by
        ],
    )?;
    audit(
        ledger,
        household_id,
        credential_id,
        device_id,
        "scope_granted",
        now,
    )?;
    Ok(true)
}

pub fn revoke(
    ledger: &Ledger,
    household_id: &str,
    credential_id: &str,
    device_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, LedgerError> {
    let changed = ledger.connection().execute(
        "UPDATE guest_grants SET revoked_at = ?4 WHERE household_id = ?1
         AND credential_id = ?2 AND device_id = ?3 AND revoked_at IS NULL",
        params![household_id, credential_id, device_id, stamp(now)],
    )?;
    if changed > 0 {
        audit(
            ledger,
            household_id,
            credential_id,
            device_id,
            "scope_revoked",
            now,
        )?;
    }
    Ok(changed > 0)
}

pub fn allowed(
    ledger: &Ledger,
    household_id: &str,
    credential_id: &str,
    device_id: &str,
    now: DateTime<Utc>,
) -> Result<Result<(), Denial>, LedgerError> {
    let credential: Option<Option<String>> = ledger
        .connection()
        .query_row(
            "SELECT revoked_at FROM credentials WHERE credential_id = ?1
         AND household_id = ?2 AND role = 'guest'",
            params![credential_id, household_id],
            |row| row.get(0),
        )
        .optional()?;
    if !matches!(credential, Some(None)) {
        return Ok(Err(Denial::CredentialRevoked));
    }
    let grant: Option<(String, Option<String>)> = ledger.connection().query_row(
        "SELECT expires_at, revoked_at FROM guest_grants
         WHERE household_id = ?1 AND credential_id = ?2 AND device_id = ?3 AND capability_id = 'power'",
        params![household_id, credential_id, device_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    Ok(match grant {
        None => Err(Denial::Missing),
        Some((_, Some(_))) => Err(Denial::Revoked),
        Some((expires_at, None)) if expires_at <= stamp(now) => Err(Denial::Expired),
        Some(_) => Ok(()),
    })
}

pub fn audit(
    ledger: &Ledger,
    household_id: &str,
    credential_id: &str,
    device_id: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    let at = stamp(now);
    let minute_bucket = &at[..16];
    ledger.connection().execute(
        "DELETE FROM guest_grant_audit WHERE at < ?1",
        [(now - Duration::days(30)).to_rfc3339_opts(SecondsFormat::Secs, true)],
    )?;
    ledger.connection().execute(
        "INSERT OR IGNORE INTO guest_grant_audit
         (household_id, credential_id, device_id, reason, at, minute_bucket)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            household_id,
            credential_id,
            device_id,
            reason,
            at,
            minute_bucket
        ],
    )?;
    Ok(())
}

pub fn list(ledger: &Ledger, household_id: &str) -> Result<Vec<GrantView>, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT credential_id, device_id, capability_id, expires_at, revoked_at
         FROM guest_grants WHERE household_id = ?1 ORDER BY credential_id, device_id LIMIT 200",
    )?;
    let rows = statement
        .query_map([household_id], |row| {
            Ok(GrantView {
                credential_id: row.get(0)?,
                device_id: row.get(1)?,
                capability_id: row.get(2)?,
                expires_at: row.get(3)?,
                revoked_at: row.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn audit_trail(ledger: &Ledger, household_id: &str) -> Result<Vec<AuditEvent>, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT credential_id, device_id, reason, at FROM guest_grant_audit
         WHERE household_id = ?1 ORDER BY sequence DESC LIMIT 200",
    )?;
    let rows = statement
        .query_map([household_id], |row| {
            Ok(AuditEvent {
                credential_id: row.get(0)?,
                device_id: row.get(1)?,
                reason: row.get(2)?,
                at: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{self, Role};

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn expiry_scope_revocation_and_credential_revocation_stop_new_commands() {
        let mut ledger = Ledger::open(":memory:").unwrap();
        let now = at("2026-12-04T10:00:00Z");
        let pairing = identity::start_pairing(
            &mut ledger,
            "home:one",
            Role::Guest,
            "guest:one",
            "owner:one",
            now,
        )
        .unwrap();
        let issued = identity::redeem(&mut ledger, "home:one", &pairing.code, now)
            .unwrap()
            .unwrap();
        assert!(grant(
            &ledger,
            "home:one",
            &issued.credential_id,
            "ha:light.one",
            now + Duration::hours(1),
            "owner:one",
            now
        )
        .unwrap());
        assert_eq!(
            allowed(
                &ledger,
                "home:one",
                &issued.credential_id,
                "ha:light.one",
                now
            )
            .unwrap(),
            Ok(())
        );
        assert_eq!(
            allowed(
                &ledger,
                "home:one",
                &issued.credential_id,
                "ha:light.two",
                now
            )
            .unwrap(),
            Err(Denial::Missing)
        );
        assert_eq!(
            allowed(
                &ledger,
                "home:one",
                &issued.credential_id,
                "ha:light.one",
                now + Duration::hours(1)
            )
            .unwrap(),
            Err(Denial::Expired)
        );
        assert!(revoke(
            &ledger,
            "home:one",
            &issued.credential_id,
            "ha:light.one",
            now
        )
        .unwrap());
        assert_eq!(
            allowed(
                &ledger,
                "home:one",
                &issued.credential_id,
                "ha:light.one",
                now
            )
            .unwrap(),
            Err(Denial::Revoked)
        );
        assert!(identity::revoke(
            &mut ledger,
            "home:one",
            &issued.credential_id,
            "owner:one",
            now
        )
        .unwrap());
        assert_eq!(
            allowed(
                &ledger,
                "home:one",
                &issued.credential_id,
                "ha:light.one",
                now
            )
            .unwrap(),
            Err(Denial::CredentialRevoked)
        );
        assert_eq!(
            audit_trail(&ledger, "home:one").unwrap()[0].reason,
            "scope_revoked"
        );
        audit(
            &ledger,
            "home:one",
            &issued.credential_id,
            "ha:light.two",
            "scope_missing",
            now,
        )
        .unwrap();
        audit(
            &ledger,
            "home:one",
            &issued.credential_id,
            "ha:light.two",
            "scope_missing",
            now,
        )
        .unwrap();
        assert_eq!(
            audit_trail(&ledger, "home:one")
                .unwrap()
                .iter()
                .filter(|event| event.reason == "scope_missing")
                .count(),
            1
        );
    }
}
