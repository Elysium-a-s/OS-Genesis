//! Explicitly approved local voice names and preferences. No audio, token or
//! Behavior data shares this table. No external transfer path exists.

use chrono::{SecondsFormat, Utc};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::ledger::{Ledger, LedgerError};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS voice_memory (
    household_id TEXT NOT NULL,
    key TEXT NOT NULL,
    kind TEXT NOT NULL,
    value TEXT NOT NULL,
    approved_at TEXT NOT NULL,
    PRIMARY KEY (household_id, key)
);
CREATE TABLE IF NOT EXISTS voice_privacy (
    household_id TEXT PRIMARY KEY,
    child_profile INTEGER NOT NULL CHECK (child_profile IN (0, 1))
);";

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    RoomName,
    Preference,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::RoomName => "room_name",
            Self::Preference => "preference",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Item {
    pub key: String,
    pub kind: String,
    pub value: String,
    pub approved_at: String,
}

#[derive(Debug, Serialize)]
pub struct Export {
    pub schema_version: u32,
    pub child_profile: bool,
    pub external_transfer_enabled: bool,
    pub items: Vec<Item>,
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

pub fn put(
    ledger: &Ledger,
    household_id: &str,
    key: &str,
    kind: Kind,
    value: &str,
    approved: bool,
) -> Result<(), LedgerError> {
    if !approved || !valid_key(key) || value.trim().is_empty() || value.chars().count() > 80 {
        return Err(LedgerError::Invalid("voice memory approval or value"));
    }
    ledger.connection().execute(
        "INSERT INTO voice_memory (household_id, key, kind, value, approved_at)
         VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(household_id, key) DO UPDATE SET
         kind = excluded.kind, value = excluded.value, approved_at = excluded.approved_at",
        params![
            household_id,
            key,
            kind.as_str(),
            value.trim(),
            Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
        ],
    )?;
    Ok(())
}

pub fn get(ledger: &Ledger, household_id: &str, key: &str) -> Result<Option<String>, LedgerError> {
    ledger
        .connection()
        .query_row(
            "SELECT value FROM voice_memory WHERE household_id = ?1 AND key = ?2",
            params![household_id, key],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
}

pub fn export(ledger: &Ledger, household_id: &str) -> Result<Export, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT key, kind, value, approved_at FROM voice_memory
         WHERE household_id = ?1 ORDER BY key",
    )?;
    let items = statement
        .query_map([household_id], |row| {
            Ok(Item {
                key: row.get(0)?,
                kind: row.get(1)?,
                value: row.get(2)?,
                approved_at: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let child_profile = ledger
        .connection()
        .query_row(
            "SELECT child_profile FROM voice_privacy WHERE household_id = ?1",
            [household_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0)
        != 0;
    Ok(Export {
        schema_version: 1,
        child_profile,
        external_transfer_enabled: false,
        items,
    })
}

pub fn set_child_profile(
    ledger: &Ledger,
    household_id: &str,
    child: bool,
) -> Result<(), LedgerError> {
    ledger.connection().execute(
        "INSERT INTO voice_privacy (household_id, child_profile) VALUES (?1, ?2)
         ON CONFLICT(household_id) DO UPDATE SET child_profile = excluded.child_profile",
        params![household_id, child as i64],
    )?;
    Ok(())
}

pub fn delete(ledger: &Ledger, household_id: &str, key: Option<&str>) -> Result<(), LedgerError> {
    if let Some(key) = key {
        if !valid_key(key) {
            return Err(LedgerError::Invalid("voice memory key"));
        }
        ledger.connection().execute(
            "DELETE FROM voice_memory WHERE household_id = ?1 AND key = ?2",
            params![household_id, key],
        )?;
    } else {
        ledger.connection().execute(
            "DELETE FROM voice_memory WHERE household_id = ?1",
            [household_id],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletion_is_scoped_to_one_household() {
        let ledger = Ledger::open(":memory:").unwrap();
        put(
            &ledger,
            "home:one",
            "living_room_name",
            Kind::RoomName,
            "Salón",
            true,
        )
        .unwrap();
        put(
            &ledger,
            "home:two",
            "living_room_name",
            Kind::RoomName,
            "Obývačka",
            true,
        )
        .unwrap();
        delete(&ledger, "home:one", None).unwrap();
        assert!(get(&ledger, "home:one", "living_room_name")
            .unwrap()
            .is_none());
        assert_eq!(
            get(&ledger, "home:two", "living_room_name")
                .unwrap()
                .as_deref(),
            Some("Obývačka")
        );
    }
}
