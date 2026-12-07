//! Owner-only, read-only view of the current household's dependency graph.
//! An HA endpoint is not a native Genesis adapter and an approved plan is not
//! evidence that a command has succeeded on a device.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::{
    identity::{CredentialView, Role},
    physical_identity::EndpointIdentity,
    rule_plan::Plan,
};

#[derive(Clone, Debug, Serialize)]
pub struct Node {
    pub id: String,
    pub kind: &'static str,
    pub label: String,
    pub state: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
    pub relation: &'static str,
    pub source: &'static str,
}

#[derive(Debug, Serialize)]
pub struct AdapterImpact {
    pub adapter_id: String,
    pub endpoint_ids: Vec<String>,
    pub physical_device_ids: Vec<String>,
    pub plan_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub adapter_impacts: Vec<AdapterImpact>,
    /// False when the HA registry is incomplete; absence of an edge then does
    /// not prove the absence of a dependency.
    pub complete: bool,
}

pub fn build(
    endpoints: &[EndpointIdentity],
    approved_plans: &[(Plan, String)],
    credentials: &[CredentialView],
    owner_actor_id: &str,
    ha_state: &str,
    registry_complete: bool,
) -> Graph {
    let adapter = "adapter:home_assistant".to_owned();
    let mut nodes = BTreeMap::new();
    let mut edges = Vec::new();
    nodes.insert(
        adapter.clone(),
        Node {
            id: adapter.clone(),
            kind: "integration",
            label: "Home Assistant".into(),
            state: Some(ha_state.to_owned()),
        },
    );
    let mut endpoint_ids = BTreeSet::new();
    let mut physical_ids = BTreeSet::new();
    for endpoint in endpoints {
        let endpoint_node = format!("endpoint:{}", endpoint.endpoint_id);
        let physical_node = format!("device:{}", endpoint.physical_id);
        endpoint_ids.insert(endpoint.endpoint_id.clone());
        physical_ids.insert(endpoint.physical_id.clone());
        nodes.entry(physical_node.clone()).or_insert_with(|| Node {
            id: physical_node.clone(),
            kind: "physical_device",
            label: endpoint.name.clone(),
            state: Some(endpoint.availability.clone()),
        });
        nodes.insert(
            endpoint_node.clone(),
            Node {
                id: endpoint_node.clone(),
                kind: "endpoint",
                label: endpoint.name.clone(),
                state: Some(endpoint.availability.clone()),
            },
        );
        edges.push(Edge {
            from: physical_node,
            to: endpoint_node.clone(),
            relation: "has_endpoint",
            source: "physical_identity",
        });
        edges.push(Edge {
            from: endpoint_node,
            to: adapter.clone(),
            relation: "uses_integration",
            source: "ha_inventory",
        });
    }

    let mut affected_plans = BTreeSet::new();
    let mut unresolved_target = false;
    for (plan, approver) in approved_plans {
        let plan_node = format!("plan:{}", plan.plan_id);
        nodes.insert(
            plan_node.clone(),
            Node {
                id: plan_node.clone(),
                kind: "rule",
                label: plan.plan_id.clone(),
                state: Some(format!("revision:{}", plan.revision)),
            },
        );
        let actor_node = format!("actor:{approver}");
        nodes.entry(actor_node.clone()).or_insert_with(|| Node {
            id: actor_node.clone(),
            kind: "person",
            label: approver.clone(),
            state: None,
        });
        edges.push(Edge {
            from: actor_node,
            to: plan_node.clone(),
            relation: "approved",
            source: "approved_plan",
        });
        for step in &plan.steps {
            let (target, affected) = if physical_ids.contains(&step.device_id) {
                (format!("device:{}", step.device_id), true)
            } else if endpoint_ids.contains(&step.device_id) {
                (format!("endpoint:{}", step.device_id), true)
            } else {
                unresolved_target = true;
                let id = format!("unresolved:{}", step.device_id);
                nodes.entry(id.clone()).or_insert_with(|| Node {
                    id: id.clone(),
                    kind: "unresolved_target",
                    label: step.device_id.clone(),
                    state: Some("unknown".into()),
                });
                (id, false)
            };
            edges.push(Edge {
                from: plan_node.clone(),
                to: target,
                relation: "targets",
                source: "approved_plan",
            });
            if affected {
                affected_plans.insert(plan.plan_id.clone());
            }
        }
    }

    let mut actors = BTreeMap::new();
    actors.insert(owner_actor_id.to_owned(), Role::Owner);
    for credential in credentials.iter().filter(|item| item.revoked_at.is_none()) {
        actors.insert(credential.actor_id.clone(), credential.role);
    }
    for (actor, role) in actors {
        let actor_node = format!("actor:{actor}");
        let role_node = format!("role:{}", role.as_str());
        nodes.entry(actor_node.clone()).or_insert_with(|| Node {
            id: actor_node.clone(),
            kind: "person",
            label: actor,
            state: None,
        });
        nodes.entry(role_node.clone()).or_insert_with(|| Node {
            id: role_node.clone(),
            kind: "role",
            label: role.as_str().into(),
            state: None,
        });
        edges.push(Edge {
            from: actor_node,
            to: role_node,
            relation: "has_role",
            source: "credential",
        });
    }

    Graph {
        nodes: nodes.into_values().collect(),
        edges,
        adapter_impacts: vec![AdapterImpact {
            adapter_id: adapter,
            endpoint_ids: endpoint_ids.into_iter().collect(),
            physical_device_ids: physical_ids.into_iter().collect(),
            plan_ids: affected_plans.into_iter().collect(),
        }],
        complete: registry_complete && !unresolved_target,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_impact_follows_physical_and_endpoint_targets_without_claiming_unknowns() {
        let endpoints = vec![EndpointIdentity {
            endpoint_id: "ha:light.one".into(),
            physical_id: "physical:one".into(),
            name: "Light".into(),
            area_id: None,
            availability: "online".into(),
            power: Some(false),
        }];
        let plan: Plan = serde_json::from_value(serde_json::json!({
            "schema_version":"1.0", "kind":"rule_plan", "household_id":"home:one",
            "plan_id":"plan:one", "revision":1,
            "actor":{"actor_type":"user","actor_id":"owner:one"},
            "trigger":{"type":"manual"}, "conditions":[],
            "steps":[{"step_id":"step:one","device_id":"physical:one",
                "capability_id":"power","operation":"set","value":true,
                "depends_on":[],"required_role":"owner",
                "requires_confirmation":false,"on_failure":"stop"}]
        }))
        .unwrap();
        let graph = build(
            &endpoints,
            &[(plan.clone(), "owner:one".into())],
            &[],
            "owner:one",
            "connected",
            true,
        );
        assert_eq!(graph.adapter_impacts[0].plan_ids, ["plan:one"]);
        assert!(graph.edges.iter().any(|edge| edge.from == "plan:plan:one"
            && edge.to == "device:physical:one"
            && edge.source == "approved_plan"));
        assert!(graph.complete);

        let mut missing = plan;
        missing.plan_id = "plan:missing".into();
        missing.steps[0].device_id = "physical:missing".into();
        let incomplete = build(
            &endpoints,
            &[(missing, "owner:one".into())],
            &[],
            "owner:one",
            "connected",
            true,
        );
        assert!(!incomplete.complete);
        assert!(incomplete.adapter_impacts[0].plan_ids.is_empty());
    }
}
