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
        let existing: Option<String> = ledger.connection().query_row(
            "SELECT physical_id FROM physical_endpoints WHERE household_id = ?1 AND endpoint_id = ?2",
            params![household_id, endpoint], |row| row.get(0),
        ).optional()?;
        let from_source: Option<String> = if existing.is_none() {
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
        let physical_id = existing
            .or(from_source)
            .unwrap_or_else(|| format!("physical:{}", Uuid::new_v4()));
        ledger.connection().execute(
            "INSERT INTO physical_endpoints (household_id, endpoint_id, physical_id, source_key, hardware_ref, name, last_seen_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(household_id, endpoint_id) DO UPDATE SET
               source_key = COALESCE(excluded.source_key, physical_endpoints.source_key),
               hardware_ref = COALESCE(excluded.hardware_ref, physical_endpoints.hardware_ref),
               name = excluded.name, last_seen_at = excluded.last_seen_at",
            params![household_id, endpoint, physical_id, source_key, hardware_ref,
                device.name, Utc::now().to_rfc3339()],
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
        "UPDATE physical_endpoints SET physical_id = ?1 WHERE household_id = ?2 AND physical_id = ?3",
        params![keep.physical_id, household_id, join.physical_id],
    )?;
    Ok(true)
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
        assert!(proposals(&after, &rooms).is_empty());
    }
}
