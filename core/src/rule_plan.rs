//! Runtime validation of the v1 Rule/Plan contract against the live HA inventory.
//! A valid document is still not permission to send a command.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    ha::{Availability, Device},
    identity::Role,
    ledger::{Actor, ActorType},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlanActor {
    pub actor_type: ActorType,
    pub actor_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub schema_version: String,
    pub kind: String,
    pub household_id: String,
    pub plan_id: String,
    pub revision: u64,
    pub actor: PlanActor,
    pub trigger: Trigger,
    pub conditions: Vec<Condition>,
    pub steps: Vec<Step>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Trigger {
    Manual,
    At {
        at: String,
    },
    DeviceState {
        device_id: String,
        capability_id: String,
        value: Value,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Condition {
    StateEquals {
        device_id: String,
        capability_id: String,
        value: Value,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailurePolicy {
    Stop,
    Notify,
    Compensate,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub step_id: String,
    pub device_id: String,
    pub capability_id: String,
    pub operation: String,
    pub value: Value,
    pub depends_on: Vec<String>,
    pub required_role: Role,
    pub requires_confirmation: bool,
    pub on_failure: FailurePolicy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rejection {
    Contract,
    ForeignHousehold,
    Actor,
    Role,
    Confirmation,
    Capability,
    StaleState,
    Dependency,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

fn role_allows(actual: Role, required: Role) -> bool {
    match (actual, required) {
        (Role::Owner, Role::Owner | Role::Member | Role::Guest) => true,
        (Role::Member, Role::Member | Role::Guest) => true,
        (Role::Guest, Role::Guest) => true,
        (Role::Service, Role::Service) => true,
        _ => false,
    }
}

fn device<'a>(devices: &'a [Device], id: &str, capability: &str) -> Result<&'a Device, Rejection> {
    devices
        .iter()
        .find(|item| item.device_id == id && item.capability_id == capability)
        .ok_or(Rejection::Capability)
}

fn boolean_power(value: &Value, capability: &str) -> bool {
    capability == "power" && value.is_boolean()
}

/// Returns stable dependency order. Only HA boolean power is currently executable.
/// A state that HA has not confirmed as online and known is never a condition.
pub fn validate(
    plan: &Plan,
    household_id: &str,
    caller: &Actor,
    role: Role,
    devices: &[Device],
) -> Result<Vec<usize>, Rejection> {
    if plan.schema_version != "1.0"
        || plan.kind != "rule_plan"
        || !valid_id(&plan.household_id)
        || !valid_id(&plan.plan_id)
        || plan.revision == 0
        || plan.conditions.len() > 16
        || plan.steps.is_empty()
        || plan.steps.len() > 32
    {
        return Err(Rejection::Contract);
    }
    if plan.household_id != household_id {
        return Err(Rejection::ForeignHousehold);
    }
    if !valid_id(&plan.actor.actor_id)
        || plan.actor.actor_type != caller.actor_type
        || plan.actor.actor_id != caller.actor_id
    {
        return Err(Rejection::Actor);
    }
    match &plan.trigger {
        Trigger::Manual => {}
        Trigger::At { .. } | Trigger::DeviceState { .. } => return Err(Rejection::Contract),
    }
    for condition in &plan.conditions {
        let Condition::StateEquals {
            device_id,
            capability_id,
            value,
        } = condition;
        if !boolean_power(value, capability_id) {
            return Err(Rejection::Capability);
        }
        let item = device(devices, device_id, capability_id)?;
        if item.availability != Availability::Online || item.power != value.as_bool() {
            return Err(Rejection::StaleState);
        }
    }

    let mut by_id = BTreeMap::new();
    for (index, step) in plan.steps.iter().enumerate() {
        if !valid_id(&step.step_id)
            || !valid_id(&step.device_id)
            || step.operation != "set"
            || !boolean_power(&step.value, &step.capability_id)
            || step.depends_on.len() > 31
        {
            return Err(Rejection::Contract);
        }
        if !role_allows(role, step.required_role) || role == Role::Guest {
            return Err(Rejection::Role);
        }
        if step.requires_confirmation {
            return Err(Rejection::Confirmation);
        }
        if step.on_failure != FailurePolicy::Stop {
            return Err(Rejection::Contract);
        }
        let item = device(devices, &step.device_id, &step.capability_id)?;
        if !item.writable || item.availability != Availability::Online {
            return Err(Rejection::Capability);
        }
        if by_id.insert(step.step_id.as_str(), index).is_some() {
            return Err(Rejection::Dependency);
        }
    }
    let mut order = Vec::with_capacity(plan.steps.len());
    let mut done = BTreeSet::new();
    while order.len() < plan.steps.len() {
        let mut progressed = false;
        for (index, step) in plan.steps.iter().enumerate() {
            if done.contains(step.step_id.as_str()) {
                continue;
            }
            if step
                .depends_on
                .iter()
                .any(|id| id == &step.step_id || !by_id.contains_key(id.as_str()))
            {
                return Err(Rejection::Dependency);
            }
            if step.depends_on.iter().all(|id| done.contains(id.as_str())) {
                done.insert(step.step_id.as_str());
                order.push(index);
                progressed = true;
            }
        }
        if !progressed {
            return Err(Rejection::Dependency);
        }
    }
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ha::StateSource;

    fn light(id: &str) -> Device {
        Device {
            device_id: id.into(),
            provider: "home_assistant",
            provider_device_ref: "light.test".into(),
            name: "Light".into(),
            capability_id: "power",
            capability_type: "switch",
            writable: true,
            power: Some(false),
            observed_at: None,
            received_at: "2026-12-03T20:00:00Z".into(),
            state_source: StateSource::HaSnapshot,
            availability: Availability::Online,
        }
    }

    fn plan() -> Plan {
        serde_json::from_str(include_str!(
            "../../contracts/rules/v1/examples/light-manual.json"
        ))
        .unwrap()
    }

    fn actor() -> Actor {
        Actor {
            actor_type: ActorType::User,
            actor_id: "user:alice".into(),
        }
    }

    #[test]
    fn manual_plan_validates_against_live_inventory() {
        let plan = plan();
        assert_eq!(
            validate(
                &plan,
                "home:demo",
                &actor(),
                Role::Member,
                &[light("device:living-light")]
            ),
            Ok(vec![0])
        );
        assert_eq!(
            validate(
                &plan,
                "home:other",
                &actor(),
                Role::Member,
                &[light("device:living-light")]
            ),
            Err(Rejection::ForeignHousehold)
        );
    }

    #[test]
    fn actor_cannot_carry_unreviewed_fields() {
        let mut raw = serde_json::to_value(plan()).unwrap();
        raw["actor"]["role"] = Value::String("owner".into());
        assert!(serde_json::from_value::<Plan>(raw).is_err());
    }

    #[test]
    fn confirmation_and_missing_device_fail_closed() {
        let mut plan = plan();
        plan.steps[0].requires_confirmation = true;
        assert_eq!(
            validate(
                &plan,
                "home:demo",
                &actor(),
                Role::Member,
                &[light("device:living-light")]
            ),
            Err(Rejection::Confirmation)
        );
        plan.steps[0].requires_confirmation = false;
        assert_eq!(
            validate(&plan, "home:demo", &actor(), Role::Member, &[]),
            Err(Rejection::Capability)
        );
    }

    #[test]
    fn dependency_cycle_is_rejected() {
        let mut plan = plan();
        plan.steps[0].depends_on.push("step:light".into());
        assert_eq!(
            validate(
                &plan,
                "home:demo",
                &actor(),
                Role::Owner,
                &[light("device:living-light")]
            ),
            Err(Rejection::Dependency)
        );
    }

    #[test]
    fn dependent_step_runs_after_its_prerequisite() {
        let mut plan: Plan = serde_json::from_str(include_str!(
            "../../contracts/rules/v1/examples/movie-scene.json"
        ))
        .unwrap();
        plan.conditions[0] = Condition::StateEquals {
            device_id: "device:living-light".into(),
            capability_id: "power".into(),
            value: Value::Bool(false),
        };
        plan.steps.swap(0, 1);
        plan.steps[0].on_failure = FailurePolicy::Stop;
        let devices = [light("device:living-light"), light("device:living-tv")];
        assert_eq!(
            validate(&plan, "home:demo", &actor(), Role::Member, &devices),
            Ok(vec![1, 0])
        );
    }
}
