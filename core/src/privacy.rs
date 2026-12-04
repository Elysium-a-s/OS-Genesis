//! Actor-scoped privacy export and erasure. Operational command evidence and
//! active access grants are never deleted by a transcript erasure.

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{params, TransactionBehavior};
use serde::Serialize;
use uuid::Uuid;

use crate::ledger::{Ledger, LedgerError};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS privacy_erasure_audit (
    event_id TEXT PRIMARY KEY,
    household_id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    category TEXT NOT NULL,
    affected_rows INTEGER NOT NULL,
    at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS privacy_erasure_audit_household
    ON privacy_erasure_audit(household_id, at);";

pub const TRANSCRIPT_RETENTION_DAYS: i64 = 30;

#[derive(Debug, Serialize)]
pub struct Transcript {
    pub command_id: String,
    pub text: String,
    pub at: String,
}

#[derive(Debug, Serialize)]
pub struct PendingTranscript {
    pub text: String,
    pub requested_at: String,
    pub expires_at: String,
}

#[derive(Debug, Serialize)]
pub struct Export {
    pub schema_version: u32,
    pub category: &'static str,
    pub retention_days: i64,
    pub transcripts: Vec<Transcript>,
    pub pending: Vec<PendingTranscript>,
}

#[derive(Debug, Serialize)]
pub struct Erasure {
    pub category: &'static str,
    pub affected_rows: usize,
    pub audit_event_id: String,
}

fn stamp(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Purge the content, not the command or confirmation row. Command outcomes
/// remain available for idempotency, incident recovery and physical evidence.
pub fn purge_expired(ledger: &Ledger, now: DateTime<Utc>) -> Result<usize, LedgerError> {
    let cutoff = now - Duration::days(TRANSCRIPT_RETENTION_DAYS);
    let commands = ledger.connection().execute(
        "UPDATE voice_commands SET transcript = NULL
         WHERE transcript IS NOT NULL AND at < ?1",
        [cutoff.to_rfc3339_opts(SecondsFormat::Millis, true)],
    )?;
    let confirmations = ledger.connection().execute(
        "UPDATE voice_confirmations SET transcript = NULL
         WHERE transcript IS NOT NULL AND requested_at < ?1",
        [stamp(cutoff)],
    )?;
    Ok(commands + confirmations)
}

pub fn export_transcripts(
    ledger: &Ledger,
    household_id: &str,
    actor_id: &str,
    now: DateTime<Utc>,
) -> Result<Export, LedgerError> {
    purge_expired(ledger, now)?;
    let mut statement = ledger.connection().prepare(
        "SELECT v.command_id, v.transcript, v.at FROM voice_commands v
         JOIN commands c ON c.command_id = v.command_id
         WHERE v.household_id = ?1 AND c.household_id = ?1
           AND json_extract(c.intent_json, '$.actor.actor_type') = 'user'
           AND json_extract(c.intent_json, '$.actor.actor_id') = ?2
           AND v.transcript IS NOT NULL ORDER BY v.at, v.command_id",
    )?;
    let transcripts = statement
        .query_map(params![household_id, actor_id], |row| {
            Ok(Transcript {
                command_id: row.get(0)?,
                text: row.get(1)?,
                at: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut statement = ledger.connection().prepare(
        "SELECT transcript, requested_at, expires_at
         FROM voice_confirmations WHERE household_id = ?1 AND actor_id = ?2
           AND transcript IS NOT NULL AND used_at IS NULL AND expires_at > ?3
         ORDER BY requested_at",
    )?;
    let pending = statement
        .query_map(params![household_id, actor_id, stamp(now)], |row| {
            Ok(PendingTranscript {
                text: row.get(0)?,
                requested_at: row.get(1)?,
                expires_at: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Export {
        schema_version: 1,
        category: "voice_transcripts",
        retention_days: TRANSCRIPT_RETENTION_DAYS,
        transcripts,
        pending,
    })
}

/// Clear only the caller's content. The audit records category and count, no
/// text, command intent, token, or confirmation secret.
pub fn erase_transcripts(
    ledger: &mut Ledger,
    household_id: &str,
    actor_id: &str,
    now: DateTime<Utc>,
) -> Result<Erasure, LedgerError> {
    purge_expired(ledger, now)?;
    let tx = ledger
        .connection_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let commands = tx.execute(
        "UPDATE voice_commands SET transcript = NULL WHERE transcript IS NOT NULL
         AND household_id = ?1 AND command_id IN (
           SELECT command_id FROM commands WHERE household_id = ?1
             AND json_extract(intent_json, '$.actor.actor_type') = 'user'
             AND json_extract(intent_json, '$.actor.actor_id') = ?2)",
        params![household_id, actor_id],
    )?;
    let confirmations = tx.execute(
        "UPDATE voice_confirmations SET transcript = NULL
         WHERE household_id = ?1 AND actor_id = ?2 AND transcript IS NOT NULL",
        params![household_id, actor_id],
    )?;
    let event_id = Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO privacy_erasure_audit
         (event_id, household_id, actor_id, category, affected_rows, at)
         VALUES (?1, ?2, ?3, 'voice_transcripts', ?4, ?5)",
        params![
            event_id,
            household_id,
            actor_id,
            (commands + confirmations) as i64,
            stamp(now)
        ],
    )?;
    tx.commit()?;
    Ok(Erasure {
        category: "voice_transcripts",
        affected_rows: commands + confirmations,
        audit_event_id: event_id,
    })
}

#[derive(Debug, Serialize)]
pub struct ErasureAudit {
    pub event_id: String,
    pub category: String,
    pub affected_rows: i64,
    pub at: String,
}

pub fn erasure_audit(
    ledger: &Ledger,
    household_id: &str,
    actor_id: &str,
) -> Result<Vec<ErasureAudit>, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT event_id, category, affected_rows, at FROM privacy_erasure_audit
         WHERE household_id = ?1 AND actor_id = ?2 ORDER BY at DESC LIMIT 200",
    )?;
    let rows = statement.query_map(params![household_id, actor_id], |row| {
        Ok(ErasureAudit {
            event_id: row.get(0)?,
            category: row.get(1)?,
            affected_rows: row.get(2)?,
            at: row.get(3)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{Actor, ActorType, CommandRequest};
    use serde_json::Value;

    fn voice_row(
        ledger: &mut Ledger,
        home: &str,
        actor: &str,
        id: &str,
        text: &str,
        at: DateTime<Utc>,
    ) {
        ledger
            .accept(CommandRequest {
                household_id: home.into(),
                command_id: id.into(),
                device_id: "ha:light.living".into(),
                capability_id: "power".into(),
                value: Value::Bool(true),
                actor: Actor {
                    actor_type: ActorType::User,
                    actor_id: actor.into(),
                },
                idempotency_key: id.into(),
                correlation_id: id.into(),
            })
            .unwrap();
        ledger
            .connection()
            .execute(
                "INSERT INTO voice_commands (command_id, household_id, intent, transcript, at)
             VALUES (?1, ?2, 'power', ?3, ?4)",
                params![
                    id,
                    home,
                    text,
                    at.to_rfc3339_opts(SecondsFormat::Millis, true)
                ],
            )
            .unwrap();
    }

    #[test]
    fn personal_export_and_erasure_do_not_touch_another_actor_or_command_evidence() {
        let mut ledger = Ledger::in_memory().unwrap();
        let now = Utc::now();
        voice_row(
            &mut ledger,
            "home:one",
            "alice",
            "cmd:alice",
            "Súkromný prepis",
            now,
        );
        voice_row(
            &mut ledger,
            "home:one",
            "bob",
            "cmd:bob",
            "Bobov prepis",
            now,
        );
        voice_row(
            &mut ledger,
            "home:two",
            "alice",
            "cmd:other-home",
            "Iný dom",
            now,
        );
        let export = export_transcripts(&ledger, "home:one", "alice", now).unwrap();
        assert_eq!(export.transcripts.len(), 1);
        assert_eq!(export.transcripts[0].text, "Súkromný prepis");
        let erased = erase_transcripts(&mut ledger, "home:one", "alice", now).unwrap();
        assert_eq!(erased.affected_rows, 1);
        assert!(export_transcripts(&ledger, "home:one", "alice", now)
            .unwrap()
            .transcripts
            .is_empty());
        assert_eq!(
            export_transcripts(&ledger, "home:one", "bob", now)
                .unwrap()
                .transcripts
                .len(),
            1
        );
        assert_eq!(
            export_transcripts(&ledger, "home:two", "alice", now)
                .unwrap()
                .transcripts
                .len(),
            1
        );
        assert!(ledger.get("cmd:alice").unwrap().is_some());
        let audit =
            serde_json::to_string(&erasure_audit(&ledger, "home:one", "alice").unwrap()).unwrap();
        assert!(!audit.contains("Súkromný prepis"));
        assert!(erasure_audit(&ledger, "home:one", "bob")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn retention_scrubs_old_text_but_preserves_the_command() {
        let mut ledger = Ledger::in_memory().unwrap();
        let now = Utc::now();
        voice_row(
            &mut ledger,
            "home:one",
            "alice",
            "cmd:old",
            "Starý prepis",
            now - Duration::days(31),
        );
        voice_row(
            &mut ledger,
            "home:one",
            "alice",
            "cmd:new",
            "Nový prepis",
            now,
        );
        assert_eq!(purge_expired(&ledger, now).unwrap(), 1);
        let export = export_transcripts(&ledger, "home:one", "alice", now).unwrap();
        assert_eq!(export.transcripts.len(), 1);
        assert_eq!(export.transcripts[0].command_id, "cmd:new");
        assert!(ledger.get("cmd:old").unwrap().is_some());
    }
}
