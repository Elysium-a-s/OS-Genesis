//! Read-only health interpretation of HA link and inventory evidence.
//! Recommendations never execute a repair or create a command.

use serde::Serialize;

use crate::ha::{Availability, Device, LinkState, LinkStatus};

#[derive(Debug, Serialize)]
pub struct Finding {
    pub status: &'static str,
    pub reason_code: &'static str,
    pub explanation: &'static str,
    pub suggested_action: &'static str,
    pub automatic_action: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct DeviceFinding {
    pub device_id: String,
    pub capability_id: &'static str,
    pub finding: Finding,
}

#[derive(Debug, Serialize)]
pub struct AdapterHealth {
    pub adapter: Finding,
    pub network: Finding,
    pub devices: Vec<DeviceFinding>,
}

fn finding(
    status: &'static str,
    reason_code: &'static str,
    explanation: &'static str,
    suggested_action: &'static str,
) -> Finding {
    Finding {
        status,
        reason_code,
        explanation,
        suggested_action,
        automatic_action: None,
    }
}

pub fn assess(link: &LinkStatus, devices: &[Device]) -> AdapterHealth {
    let adapter = match (link.state, link.last_error) {
        (LinkState::NotConfigured, _) => finding(
            "not_configured",
            "ha_not_configured",
            "Home Assistant adapter has no configured connection.",
            "Configure the Home Assistant URL and token.",
        ),
        (LinkState::Connecting, _) => finding(
            "pending",
            "inventory_pending",
            "The adapter is connecting or loading its first inventory.",
            "Wait for inventory loading; inspect the link if it remains pending.",
        ),
        (LinkState::Connected, _) => finding(
            "healthy",
            "inventory_loaded",
            "Home Assistant inventory was loaded.",
            "No action needed.",
        ),
        (LinkState::Disconnected, Some("authentication")) => finding(
            "failed",
            "credentials_rejected",
            "Home Assistant rejected the token; it may be invalid or expired.",
            "Check token validity and replace it if needed.",
        ),
        (LinkState::Disconnected, Some("connection")) => finding(
            "failed",
            "hub_unreachable",
            "The Home Assistant connection could not be opened.",
            "Check that the hub is running and reachable on the local network.",
        ),
        (LinkState::Disconnected, Some("protocol")) => finding(
            "failed",
            "ha_protocol_error",
            "The Home Assistant response was not usable.",
            "Inspect the adapter and Home Assistant logs without sharing credentials.",
        ),
        (LinkState::Disconnected, _) => finding(
            "failed",
            "ha_connection_lost",
            "The Home Assistant session ended.",
            "Check the hub and network connection.",
        ),
    };
    let network = match (link.state, link.last_error) {
        (LinkState::Connected, _) | (LinkState::Disconnected, Some("authentication")) => finding(
            "reachable",
            "ha_response_received",
            "The hub responded to the adapter.",
            "No network action needed.",
        ),
        (LinkState::Disconnected, Some("connection")) => finding(
            "unknown",
            "network_or_hub_unreachable",
            "The adapter could not reach the hub; the network and hub are not separately verified.",
            "Check local network connectivity and hub power.",
        ),
        _ => finding(
            "unknown",
            "network_not_verified",
            "The adapter has no current evidence of network reachability.",
            "Check the adapter connection state.",
        ),
    };
    let devices = devices
        .iter()
        .map(|device| {
            let finding = if link.state != LinkState::Connected {
                finding(
                    "unknown",
                    "adapter_disconnected",
                    "The adapter cannot confirm the current device state.",
                    "Restore the Home Assistant connection before checking this device.",
                )
            } else {
                match device.availability {
                    Availability::Online => finding(
                        "healthy",
                        "device_online",
                        "Home Assistant reports the device online.",
                        "No action needed.",
                    ),
                    Availability::Offline => finding(
                        "failed",
                        "device_unavailable",
                        "Home Assistant reports the device unavailable.",
                        "Check device power and its connection to the hub.",
                    ),
                    Availability::Unknown => finding(
                        "unknown",
                        "device_state_unknown",
                        "Home Assistant has no confirmed current state for this device.",
                        "Refresh the device in Home Assistant and inspect its integration.",
                    ),
                }
            };
            DeviceFinding {
                device_id: device.device_id.clone(),
                capability_id: device.capability_id,
                finding,
            }
        })
        .collect();
    AdapterHealth {
        adapter,
        network,
        devices,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ha::StateSource;

    fn link(state: LinkState, last_error: Option<&'static str>) -> LinkStatus {
        LinkStatus {
            state,
            since: "2026-12-04T10:00:00Z".into(),
            last_inventory_at: None,
            last_inventory_devices: 0,
            last_error,
        }
    }

    fn device(availability: Availability) -> Device {
        Device {
            device_id: "ha:light.test".into(),
            provider: "home_assistant",
            provider_device_ref: "light.test".into(),
            name: "Test".into(),
            capability_id: "power",
            capability_type: "switch",
            writable: true,
            power: None,
            observed_at: None,
            received_at: "2026-12-04T10:00:00Z".into(),
            state_source: StateSource::HaSnapshot,
            availability,
        }
    }

    #[test]
    fn distinguishes_hub_credentials_and_device_without_automatic_repair() {
        let unreachable = assess(&link(LinkState::Disconnected, Some("connection")), &[]);
        assert_eq!(unreachable.adapter.reason_code, "hub_unreachable");
        assert_eq!(
            unreachable.network.reason_code,
            "network_or_hub_unreachable"
        );

        let rejected = assess(&link(LinkState::Disconnected, Some("authentication")), &[]);
        assert_eq!(rejected.adapter.reason_code, "credentials_rejected");
        assert_eq!(rejected.network.status, "reachable");

        let unavailable = assess(
            &link(LinkState::Connected, None),
            &[device(Availability::Offline)],
        );
        assert_eq!(
            unavailable.devices[0].finding.reason_code,
            "device_unavailable"
        );
        assert!(unavailable.adapter.automatic_action.is_none());
        assert!(unavailable.devices[0].finding.automatic_action.is_none());
    }
}
