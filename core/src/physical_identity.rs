//! Durable physical identity beside provider endpoints. The existing endpoint
//! IDs remain valid command and rule references while identity is introduced.

use std::collections::BTreeMap;

use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use uuid::Uuid;

use crate::{
    ha::{Device, RegistrySnapshot},
    ledger::{Ledger, LedgerError},
};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS physical_endpoints (
    household_id TEXT NOT NULL,
    endpoint_id TEXT NOT NULL,
    physical_id TEXT NOT NULL,
    source_key TEXT,
    hardware_ref TEXT,
    preferred INTEGER NOT NULL DEFAULT 0,
    recycled INTEGER NOT NULL DEFAULT 0,
    name TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    PRIMARY KEY (household_id, endpoint_id)
);
CREATE INDEX IF NOT EXISTS physical_endpoints_source
    ON physical_endpoints (household_id, source_key);
CREATE INDEX IF NOT EXISTS physical_endpoints_physical
    ON physical_endpoints (household_id, physical_id);";

#[derive(Clone, Debug, Serialize)]
pub struct EndpointIdentity {
    pub endpoint_id: String,
    pub physical_id: String,
    pub name: String,
    pub area_id: Option<String>,
    pub availability: String,
    pub power: Option<bool>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MergeProposal {
    pub first: EndpointIdentity,
    pub second: EndpointIdentity,
    pub evidence: &'static str,
    pub consequence: &'static str,
}

fn availability(device: &Device) -> String {
    match device.availability {
        crate::ha::Availability::Online => "online",
        crate::ha::Availability::Offline => "offline",
        crate::ha::Availability::Unknown => "unknown",
    }
    .to_owned()
}

/// Observe live endpoints without changing an existing binding. A renamed HA
/// entity reuses the physical ID through its platform and unique ID.
pub fn observe(
    ledger: &Ledger,
    household_id: &str,
    devices: &[Device],
    rooms: &RegistrySnapshot,
) -> Result<Vec<EndpointIdentity>, LedgerError> {
    let mut identities = Vec::with_capacity(devices.len());
    for device in devices {
        let endpoint = &device.device_id;
        let source_key = rooms.source_key_of_device.get(endpoint);
        let hardware_ref = rooms.hardware_ref_of_device.get(endpoint);
        let existing: Option<(String, Option<String>)> = ledger.connection().query_row(
            "SELECT physical_id, source_key FROM physical_endpoints WHERE household_id = ?1 AND endpoint_id = ?2",
            params![household_id, endpoint], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        // A provider can recycle an entity ID for different hardware. Never
        // carry its previous physical identity across a changed source key.
        let source_changed = existing.as_ref().is_some_and(|(_, stored)| {
            stored
                .as_ref()
                .zip(source_key)
                .is_some_and(|(old, current)| old != current)
        });
        let from_source: Option<String> = if existing.is_none() || source_changed {
            if let Some(key) = source_key {
                ledger.connection().query_row(
                    "SELECT physical_id FROM physical_endpoints WHERE household_id = ?1 AND source_key = ?2 ORDER BY last_seen_at DESC LIMIT 1",
                    params![household_id, key], |row| row.get(0),
                ).optional()?
            } else {
                None
            }
        } else {
            None
        };
        let retained = existing.filter(|_| !source_changed).map(|(id, _)| id);
        let new_identity = retained.is_none() && from_source.is_none();
        let physical_id = retained
            .or(from_source)
            .unwrap_or_else(|| format!("physical:{}", Uuid::new_v4()));
        ledger.connection().execute(
            "INSERT INTO physical_endpoints (household_id, endpoint_id, physical_id, source_key, hardware_ref, preferred, recycled, name, last_seen_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?8, 0, ?6, ?7)
             ON CONFLICT(household_id, endpoint_id) DO UPDATE SET
               physical_id = excluded.physical_id,
               source_key = COALESCE(excluded.source_key, physical_endpoints.source_key),
               hardware_ref = COALESCE(excluded.hardware_ref, physical_endpoints.hardware_ref),
               preferred = CASE WHEN excluded.physical_id != physical_endpoints.physical_id
                                THEN excluded.preferred ELSE physical_endpoints.preferred END,
               recycled = CASE WHEN ?9 = 1 THEN 1 ELSE physical_endpoints.recycled END,
               name = excluded.name, last_seen_at = excluded.last_seen_at",
            params![household_id, endpoint, physical_id, source_key, hardware_ref,
                device.name, Utc::now().to_rfc3339(), new_identity as i64, source_changed as i64],
        )?;
        identities.push(EndpointIdentity {
            endpoint_id: endpoint.clone(),
            physical_id,
            name: device.name.clone(),
            area_id: rooms.area_of_device.get(endpoint).cloned(),
            availability: availability(device),
            power: device.power,
        });
    }
    Ok(identities)
}

/// Only matching HA hardware registry references are sufficient evidence for
/// an automatic proposal. Names alone are deliberately not identity evidence.
pub fn proposals(endpoints: &[EndpointIdentity], rooms: &RegistrySnapshot) -> Vec<MergeProposal> {
    let mut groups: BTreeMap<&str, Vec<&EndpointIdentity>> = BTreeMap::new();
    for endpoint in endpoints {
        if let Some(key) = rooms.hardware_ref_of_device.get(&endpoint.endpoint_id) {
            groups.entry(key).or_default().push(endpoint);
        }
    }
    let mut result = Vec::new();
    for group in groups.values() {
        for (index, first) in group.iter().enumerate() {
            for second in group.iter().skip(index + 1) {
                if first.physical_id != second.physical_id {
                    result.push(MergeProposal {
                        first: (*first).clone(), second: (*second).clone(),
                        evidence: "same_home_assistant_device_registry_id",
                        consequence: "Both endpoints keep their IDs and rules; only their physical grouping changes. No device or rule is deleted.",
                    });
                }
            }
        }
    }
    result
}

/// Merge exactly a currently proposed pair. The owner chooses which stable
/// physical ID survives. Existing endpoint IDs and automation records remain.
pub fn confirm(
    ledger: &Ledger,
    household_id: &str,
    proposals: &[MergeProposal],
    keep_endpoint_id: &str,
    join_endpoint_id: &str,
) -> Result<bool, LedgerError> {
    let Some(proposal) = proposals.iter().find(|proposal| {
        (proposal.first.endpoint_id == keep_endpoint_id
            && proposal.second.endpoint_id == join_endpoint_id)
            || (proposal.second.endpoint_id == keep_endpoint_id
                && proposal.first.endpoint_id == join_endpoint_id)
    }) else {
        return Ok(false);
    };
    let (keep, join) = if proposal.first.endpoint_id == keep_endpoint_id {
        (&proposal.first, &proposal.second)
    } else {
        (&proposal.second, &proposal.first)
    };
    ledger.connection().execute(
        "UPDATE physical_endpoints SET physical_id = ?1,
           preferred = CASE WHEN endpoint_id = ?4 THEN 1 ELSE 0 END
         WHERE household_id = ?2 AND physical_id IN (?1, ?3)",
        params![
            keep.physical_id,
            household_id,
            join.physical_id,
            keep_endpoint_id
        ],
    )?;
    Ok(true)
}

/// A physical ID resolves only when the live endpoint is unambiguous. If the
/// owner merged multiple active endpoints, the explicitly kept endpoint wins.
pub fn resolve(
    ledger: &Ledger,
    household_id: &str,
    requested_id: &str,
    live: &[Device],
) -> Result<Option<Device>, LedgerError> {
    if !requested_id.starts_with("physical:") {
        if let Some(device) = live.iter().find(|item| item.device_id == requested_id) {
            if endpoint_recycled(ledger, household_id, requested_id)? {
                return Ok(None);
            }
            return Ok(Some(device.clone()));
        }
        let physical_id: Option<String> = ledger.connection().query_row(
            "SELECT physical_id FROM physical_endpoints WHERE household_id = ?1 AND endpoint_id = ?2",
            params![household_id, requested_id], |row| row.get(0),
        ).optional()?;
        return match physical_id {
            Some(id) => resolve(ledger, household_id, &id, live),
            None => Ok(None),
        };
    }
    let mut statement = ledger.connection().prepare(
        "SELECT endpoint_id, preferred FROM physical_endpoints
         WHERE household_id = ?1 AND physical_id = ?2",
    )?;
    let rows = statement.query_map(params![household_id, requested_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
    })?;
    let mut matches = Vec::new();
    for row in rows {
        let (endpoint, preferred) = row?;
        if let Some(device) = live.iter().find(|item| item.device_id == endpoint) {
            matches.push((device.clone(), preferred));
        }
    }
    if matches.len() == 1 {
        return Ok(matches.pop().map(|(device, _)| device));
    }
    let mut preferred = matches.into_iter().filter(|(_, preferred)| *preferred);
    let first = preferred.next();
    Ok(if preferred.next().is_none() {
        first.map(|(device, _)| device)
    } else {
        None
    })
}

/// Historical endpoint IDs are retained as aliases, so stored rules survive
/// a provider entity rename or an owner-confirmed physical grouping.
pub fn endpoint_aliases(
    ledger: &Ledger,
    household_id: &str,
    physical_id: &str,
) -> Result<Vec<String>, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT endpoint_id FROM physical_endpoints WHERE household_id = ?1 AND physical_id = ?2
         ORDER BY endpoint_id LIMIT 65",
    )?;
    let rows = statement.query_map(params![household_id, physical_id], |row| row.get(0))?;
    let aliases = rows.collect::<Result<Vec<String>, _>>()?;
    if aliases.len() > 64 {
        return Err(LedgerError::Invalid("too many physical endpoint aliases"));
    }
    Ok(aliases)
}

pub fn endpoint_recycled(
    ledger: &Ledger,
    household_id: &str,
    endpoint_id: &str,
) -> Result<bool, LedgerError> {
    Ok(ledger
        .connection()
        .query_row(
            "SELECT recycled FROM physical_endpoints WHERE household_id = ?1 AND endpoint_id = ?2",
            params![household_id, endpoint_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// Validation can see a physical ID as an alias of its selected live endpoint.
/// Legacy endpoint IDs remain present for existing plans.
pub fn with_physical_aliases(
    ledger: &Ledger,
    household_id: &str,
    live: &[Device],
) -> Result<Vec<Device>, LedgerError> {
    let mut result = Vec::with_capacity(live.len());
    for device in live {
        if !endpoint_recycled(ledger, household_id, &device.device_id)? {
            result.push(device.clone());
        }
    }
    let mut statement = ledger
        .connection()
        .prepare("SELECT DISTINCT physical_id FROM physical_endpoints WHERE household_id = ?1")?;
    let rows = statement.query_map([household_id], |row| row.get::<_, String>(0))?;
    for row in rows {
        let physical_id = row?;
        if let Some(mut device) = resolve(ledger, household_id, &physical_id, live)? {
            for alias in endpoint_aliases(ledger, household_id, &physical_id)? {
                if !live.iter().any(|item| item.device_id == alias) {
                    let mut old = device.clone();
                    old.device_id = alias;
                    result.push(old);
                }
            }
            device.device_id = physical_id;
            result.push(device);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ha::{Availability, StateSource};

    fn device(id: &str, name: &str) -> Device {
        Device {
            device_id: id.into(),
            provider: "home_assistant",
            provider_device_ref: id.trim_start_matches("ha:").into(),
            name: name.into(),
            capability_id: "power",
            capability_type: "switch",
            writable: true,
            power: Some(false),
            observed_at: None,
            received_at: String::new(),
            state_source: StateSource::HaSnapshot,
            availability: Availability::Online,
        }
    }

    #[test]
    fn rename_keeps_identity_and_merge_requires_current_evidence() {
        let ledger = Ledger::in_memory().unwrap();
        let mut rooms = RegistrySnapshot::default();
        rooms
            .source_key_of_device
            .insert("ha:light.old".into(), "ha:demo:uuid-1".into());
        let old = observe(&ledger, "home", &[device("ha:light.old", "Lamp")], &rooms).unwrap();
        rooms
            .source_key_of_device
            .insert("ha:light.new".into(), "ha:demo:uuid-1".into());
        let renamed = observe(&ledger, "home", &[device("ha:light.new", "Lamp")], &rooms).unwrap();
        assert_eq!(old[0].physical_id, renamed[0].physical_id);
        assert_eq!(
            resolve(
                &ledger,
                "home",
                &renamed[0].physical_id,
                &[device("ha:light.new", "Lamp")]
            )
            .unwrap()
            .unwrap()
            .device_id,
            "ha:light.new"
        );
        assert_eq!(
            resolve(
                &ledger,
                "home",
                "ha:light.old",
                &[device("ha:light.new", "Lamp")]
            )
            .unwrap()
            .unwrap()
            .device_id,
            "ha:light.new"
        );
        let aliases =
            with_physical_aliases(&ledger, "home", &[device("ha:light.new", "Lamp")]).unwrap();
        assert!(aliases
            .iter()
            .any(|device| device.device_id == renamed[0].physical_id));
        let again = observe(
            &ledger,
            "other-home",
            &[device("ha:light.new", "Lamp")],
            &rooms,
        )
        .unwrap();
        assert_ne!(again[0].physical_id, renamed[0].physical_id);
        assert!(!confirm(&ledger, "home", &[], "ha:light.old", "ha:light.new").unwrap());
    }

    #[test]
    fn proposal_and_confirmation_preserve_both_endpoint_rows() {
        let ledger = Ledger::in_memory().unwrap();
        let mut rooms = RegistrySnapshot::default();
        for id in ["ha:light.a", "ha:switch.b"] {
            rooms
                .hardware_ref_of_device
                .insert(id.into(), "ha:hardware-1".into());
        }
        let devices = [device("ha:light.a", "Lamp"), device("ha:switch.b", "Plug")];
        let before = observe(&ledger, "home", &devices, &rooms).unwrap();
        let proposed = proposals(&before, &rooms);
        assert_eq!(proposed.len(), 1);
        assert!(confirm(&ledger, "home", &proposed, "ha:light.a", "ha:switch.b").unwrap());
        let after = observe(&ledger, "home", &devices, &rooms).unwrap();
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].physical_id, after[1].physical_id);
        assert_eq!(
            resolve(&ledger, "home", &after[0].physical_id, &devices)
                .unwrap()
                .unwrap()
                .device_id,
            "ha:light.a"
        );
        assert!(proposals(&after, &rooms).is_empty());
    }

    #[test]
    fn recycled_provider_endpoint_does_not_inherit_the_previous_identity() {
        let ledger = Ledger::in_memory().unwrap();
        let mut rooms = RegistrySnapshot::default();
        rooms
            .source_key_of_device
            .insert("ha:light.same".into(), "ha:light:demo:old".into());
        let old = observe(&ledger, "home", &[device("ha:light.same", "Old")], &rooms).unwrap();
        rooms
            .source_key_of_device
            .insert("ha:light.same".into(), "ha:light:demo:new".into());
        let new = observe(&ledger, "home", &[device("ha:light.same", "New")], &rooms).unwrap();
        assert_ne!(old[0].physical_id, new[0].physical_id);
        assert!(endpoint_recycled(&ledger, "home", "ha:light.same").unwrap());
        assert!(resolve(
            &ledger,
            "home",
            "ha:light.same",
            &[device("ha:light.same", "New")]
        )
        .unwrap()
        .is_none());
        assert_eq!(
            resolve(
                &ledger,
                "home",
                &new[0].physical_id,
                &[device("ha:light.same", "New")]
            )
            .unwrap()
            .unwrap()
            .device_id,
            "ha:light.same"
        );
    }
}
