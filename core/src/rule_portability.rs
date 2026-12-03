//! Portable Rule/Plan document. Import is a preview and never registers a
//! trigger, starts a run, or sends a device command.

use std::collections::BTreeSet;

use chrono::DateTime;
use serde::{Deserialize, Serialize};

use crate::{
    ha::Device,
    rule_plan::{Condition, Plan, PlanActor, Step, Trigger},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PortableRule {
    pub format_version: u32,
    pub kind: String,
    pub plan_id: String,
    pub revision: u64,
    pub trigger: Trigger,
    pub conditions: Vec<Condition>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Serialize)]
pub struct RequiredCapability {
    pub device_id: String,
    pub capability_id: String,
    pub available: bool,
}

#[derive(Debug, Serialize)]
pub struct ImportPreview {
    pub plan: Plan,
    pub required_capabilities: Vec<RequiredCapability>,
    pub missing_devices: Vec<String>,
    pub can_activate: bool,
    pub activated: bool,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

fn valid_rule(rule: &PortableRule) -> bool {
    if rule.format_version != 1
        || rule.kind != "rule_plan"
        || !valid_id(&rule.plan_id)
        || rule.revision == 0
        || rule.conditions.len() > 16
        || rule.steps.is_empty()
        || rule.steps.len() > 32
    {
        return false;
    }
    let trigger_valid = match &rule.trigger {
        Trigger::Manual => true,
        Trigger::At { at } => at.ends_with('Z') && DateTime::parse_from_rfc3339(at).is_ok(),
        Trigger::DeviceState {
            device_id,
            capability_id,
            value,
        } => valid_id(device_id) && capability_id == "power" && value.is_boolean(),
    };
    if !trigger_valid
        || rule.conditions.iter().any(|condition| {
            let Condition::StateEquals {
                device_id,
                capability_id,
                value,
            } = condition;
            !valid_id(device_id) || capability_id != "power" || !value.is_boolean()
        })
    {
        return false;
    }
    let mut ids = BTreeSet::new();
    for step in &rule.steps {
        if !valid_id(&step.step_id)
            || !valid_id(&step.device_id)
            || !valid_id(&step.capability_id)
            || step.operation != "set"
            || step.capability_id != "power"
            || !step.value.is_boolean()
            || !ids.insert(step.step_id.as_str())
        {
            return false;
        }
    }
    if !rule.steps.iter().all(|step| {
        step.depends_on
            .iter()
            .all(|id| id != &step.step_id && ids.contains(id.as_str()))
    }) {
        return false;
    }
    let mut done = BTreeSet::new();
    while done.len() < rule.steps.len() {
        let before = done.len();
        for step in &rule.steps {
            if step.depends_on.iter().all(|id| done.contains(id.as_str())) {
                done.insert(step.step_id.as_str());
            }
        }
        if done.len() == before {
            return false;
        }
    }
    true
}

pub fn export(plan: &Plan) -> Result<PortableRule, &'static str> {
    if plan.schema_version != "1.0" || plan.kind != "rule_plan" {
        return Err("unsupported rule plan");
    }
    let rule = PortableRule {
        format_version: 1,
        kind: plan.kind.clone(),
        plan_id: plan.plan_id.clone(),
        revision: plan.revision,
        trigger: plan.trigger.clone(),
        conditions: plan.conditions.clone(),
        steps: plan.steps.clone(),
    };
    if !valid_rule(&rule) {
        return Err("invalid rule plan");
    }
    Ok(rule)
}

pub fn preview(
    rule: PortableRule,
    household_id: &str,
    actor: PlanActor,
    devices: &[Device],
) -> Result<ImportPreview, &'static str> {
    if !valid_rule(&rule) || !valid_id(household_id) || !valid_id(&actor.actor_id) {
        return Err("invalid portable rule");
    }
    let mut required = BTreeSet::new();
    if let Trigger::DeviceState {
        device_id,
        capability_id,
        ..
    } = &rule.trigger
    {
        required.insert((device_id.clone(), capability_id.clone()));
    }
    for condition in &rule.conditions {
        let Condition::StateEquals {
            device_id,
            capability_id,
            ..
        } = condition;
        required.insert((device_id.clone(), capability_id.clone()));
    }
    for step in &rule.steps {
        required.insert((step.device_id.clone(), step.capability_id.clone()));
    }
    let required_capabilities: Vec<_> = required
        .into_iter()
        .map(|(device_id, capability_id)| RequiredCapability {
            available: devices.iter().any(|device| {
                device.device_id == device_id && device.capability_id == capability_id
            }),
            device_id,
            capability_id,
        })
        .collect();
    let missing_devices = required_capabilities
        .iter()
        .filter(|item| !item.available)
        .map(|item| item.device_id.clone())
        .collect();
    Ok(ImportPreview {
        plan: Plan {
            schema_version: "1.0".into(),
            kind: rule.kind,
            household_id: household_id.into(),
            plan_id: rule.plan_id,
            revision: rule.revision,
            actor,
            trigger: rule.trigger,
            conditions: rule.conditions,
            steps: rule.steps,
        },
        can_activate: false,
        activated: false,
        required_capabilities,
        missing_devices,
    })
}
