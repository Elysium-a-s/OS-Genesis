//! ELYSIUM-481: migrácia z Home Assistanta.
//!
//! Krok 1, náhľad, **iba číta**. Nič nezapíše do Genesis ani do HA, nevypne
//! automatizáciu a nezaregistruje pravidlo. Ukáže:
//!
//! * ktoré entity HA vie Genesis ovládať alebo merať a ktoré nie,
//! * ktoré ovládateľné entity patria tomu istému zariadeniu v registri HA
//!   (duplicita: jeden prístroj, dva koncové body),
//! * ktoré automatizácie HA sa dajú presne preložiť na pravidlo Genesis, a pri
//!   ostatných, ktorá časť chýba a prečo,
//! * ktoré automatizácie už v Genesis sú alebo sa navzájom opakujú.
//!
//! Preklad je **celý alebo žiadny**. Pravidlo, ktoré by stratilo podmienku,
//! oneskorenie alebo jas, by robilo niečo iné než automatizácia v HA, preto sa
//! neponúkne.
//!
//! Krok 2 je presun s návratom. Presun prebehne, iba keď vlastník potvrdí
//! odtlačok konfigurácie, ktorú videl v náhľade. Genesis pravidlo schváli
//! a až potom automatizáciu v HA vypne. Pravidlo nastavuje hodnotu, takže
//! krátke prekrytie je neškodné; opačné poradie by nechalo okno, v ktorom
//! nebeží nič. Návrat ide v opačnom poradí: automatizácia sa zapne a až potom
//! sa spúšťač v Genesis zruší. Schválené pravidlo ostane v histórii.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use futures_util::{SinkExt, StreamExt};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use uuid::Uuid;

use crate::{
    ha::{Device, HaConfig, RegistrySnapshot},
    identity::Role,
    ledger::{Ledger, LedgerError},
    rule_plan::{Condition, FailurePolicy, Plan, PlanActor, Step, Trigger},
    rule_portability::{self, PortableRule},
};

/// Najviac toľko automatizácií sa z HA prečíta.
pub const MAX_AUTOMATIONS: usize = 500;
/// Celé čítanie z HA musí skončiť do tejto doby.
const READ_TIMEOUT: Duration = Duration::from_secs(20);
/// Pravidlo Genesis unesie najviac toľko podmienok a krokov.
const MAX_CONDITIONS: usize = 16;
const MAX_STEPS: usize = 32;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum MigrationError {
    #[error("Home Assistant cannot be reached")]
    Unavailable,
    #[error("Home Assistant refused the request")]
    Refused,
}

/// Automatizácia HA, ako ju vrátil HA.
#[derive(Clone, Debug, PartialEq)]
pub struct HaAutomation {
    pub entity_id: String,
    pub name: String,
    /// Automatizácia je v HA zapnutá (`on`).
    pub enabled: bool,
    /// Konfigurácia z `automation/config`. `None`, keď ju HA nevydal.
    pub config: Option<Value>,
}

/// Čo sa z HA prečítalo.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HaSnapshot {
    pub states: Vec<Value>,
    pub automations: Vec<HaAutomation>,
    /// Automatizácií bolo viac ako `MAX_AUTOMATIONS`.
    pub truncated: bool,
}

async fn next_json(socket: &mut Socket) -> Result<Value, MigrationError> {
    loop {
        let frame = socket
            .next()
            .await
            .ok_or(MigrationError::Unavailable)?
            .map_err(|_| MigrationError::Unavailable)?;
        match frame {
            Message::Text(text) => {
                return serde_json::from_str(&text).map_err(|_| MigrationError::Unavailable)
            }
            Message::Close(_) => return Err(MigrationError::Unavailable),
            _ => {}
        }
    }
}

async fn send_json(socket: &mut Socket, value: Value) -> Result<(), MigrationError> {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .map_err(|_| MigrationError::Unavailable)
}

/// Prečíta stavy entít a konfiguráciu každej automatizácie. Posiela iba
/// `get_states` a `automation/config`; nič v HA nemení.
pub async fn read(config: &HaConfig) -> Result<HaSnapshot, MigrationError> {
    tokio::time::timeout(READ_TIMEOUT, read_session(config))
        .await
        .map_err(|_| MigrationError::Unavailable)?
}

async fn read_session(config: &HaConfig) -> Result<HaSnapshot, MigrationError> {
    let (mut socket, _) = connect_async(&config.websocket_url)
        .await
        .map_err(|_| MigrationError::Unavailable)?;
    if next_json(&mut socket).await?["type"] != "auth_required" {
        return Err(MigrationError::Unavailable);
    }
    send_json(
        &mut socket,
        json!({"type": "auth", "access_token": config.token}),
    )
    .await?;
    if next_json(&mut socket).await?["type"] != "auth_ok" {
        return Err(MigrationError::Refused);
    }
    send_json(&mut socket, json!({"id": 1, "type": "get_states"})).await?;
    let states = loop {
        let message = next_json(&mut socket).await?;
        if message["type"] != "result" || message["id"] != 1 {
            continue;
        }
        if message["success"] != true {
            return Err(MigrationError::Refused);
        }
        break message["result"].as_array().cloned().unwrap_or_default();
    };
    let mut automations: Vec<HaAutomation> = states
        .iter()
        .filter_map(|state| {
            let entity_id = state["entity_id"].as_str()?;
            entity_id.starts_with("automation.").then(|| HaAutomation {
                entity_id: entity_id.to_owned(),
                name: state["attributes"]["friendly_name"]
                    .as_str()
                    .unwrap_or(entity_id)
                    .to_owned(),
                enabled: state["state"] == "on",
                config: None,
            })
        })
        .collect();
    automations.sort_by(|left, right| left.entity_id.cmp(&right.entity_id));
    let truncated = automations.len() > MAX_AUTOMATIONS;
    automations.truncate(MAX_AUTOMATIONS);
    let first_id = 100u64;
    for (offset, automation) in automations.iter().enumerate() {
        send_json(
            &mut socket,
            json!({
                "id": first_id + offset as u64,
                "type": "automation/config",
                "entity_id": automation.entity_id,
            }),
        )
        .await?;
    }
    let mut pending = automations.len();
    while pending > 0 {
        let message = next_json(&mut socket).await?;
        let Some(id) = message["id"].as_u64() else {
            continue;
        };
        if message["type"] != "result" || id < first_id {
            continue;
        }
        let Some(automation) = automations.get_mut((id - first_id) as usize) else {
            continue;
        };
        pending -= 1;
        if message["success"] == true {
            automation.config =
                Some(message["result"]["config"].clone()).filter(|config| config.is_object());
        }
    }
    let _ = socket.close(None).await;
    Ok(HaSnapshot {
        states,
        automations,
        truncated,
    })
}

/// Doména entít HA a čo s ňou Genesis vie.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DomainSummary {
    pub domain: String,
    pub entities: usize,
    /// `power` (zapnúť a vypnúť), `energy_measurement` (iba meranie) alebo
    /// `none`.
    pub genesis_capability: &'static str,
}

/// Ovládateľná entita HA a ako ju Genesis vidí.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DeviceMapping {
    pub entity_id: String,
    pub device_id: String,
    pub name: String,
    pub capability_id: &'static str,
    /// Zariadenie v registri HA, ak ho entita má.
    pub hardware_ref: Option<String>,
    pub safety_critical: bool,
}

/// Jeden prístroj s viacerými ovládateľnými koncovými bodmi.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DeviceDuplicate {
    pub hardware_ref: String,
    pub device_ids: Vec<String>,
}

/// Časť automatizácie, ktorú Genesis nevie vyjadriť.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Missing {
    /// Kde v automatizácii, napríklad `triggers[0]` alebo `actions[2]`.
    pub part: String,
    /// Druh časti tak, ako ho HA pomenúva (`time`, `delay`, `light.turn_on`).
    pub kind: String,
    pub reason: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct AutomationMapping {
    pub entity_id: String,
    pub name: String,
    /// Automatizácia je v HA zapnutá.
    pub enabled: bool,
    /// `importable`, `not_importable`, `duplicate` alebo `config_unavailable`.
    pub status: &'static str,
    /// Prenosné pravidlo, ktoré robí presne to isté. Iba pri `importable` a
    /// `duplicate`. Dá sa poslať do importu pravidla, ktorý je tiež náhľad.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<PortableRule>,
    pub missing: Vec<Missing>,
    /// Pravidlo Genesis (`plan_id`) alebo iná automatizácia HA (`entity_id`),
    /// ktorá robí to isté.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicate_of: Option<String>,
    /// Odtlačok konfigurácie. Presun ho žiada späť, takže sa presunie presne
    /// to, čo vlastník videl, nie automatizácia medzitým zmenená v HA.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Summary {
    pub entities: usize,
    pub controllable_entities: usize,
    pub device_duplicates: usize,
    pub automations: usize,
    pub importable: usize,
    pub not_importable: usize,
    pub duplicate: usize,
    pub config_unavailable: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct MigrationPreview {
    /// Vždy `true`: náhľad nič nezmenil v Genesis ani v HA.
    pub preview: bool,
    pub generated_at: String,
    pub summary: Summary,
    pub domains: Vec<DomainSummary>,
    pub devices: Vec<DeviceMapping>,
    pub device_duplicates: Vec<DeviceDuplicate>,
    pub automations: Vec<AutomationMapping>,
    /// Automatizácií bolo viac ako `MAX_AUTOMATIONS` a zvyšok sa nečítal.
    pub automations_truncated: bool,
    /// Registre HA sa nedali prečítať celé, takže duplicity môžu chýbať.
    pub registry_partial: bool,
}

/// Odtlačok automatizácie: SHA-256 jej mena a konfigurácie, skrátený na 128
/// bitov.
pub fn fingerprint(entity_id: &str, config: &Value) -> String {
    let digest = Sha256::digest(format!("{entity_id}\n{config}").as_bytes());
    digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn domain_of(entity_id: &str) -> &str {
    entity_id
        .split_once('.')
        .map_or(entity_id, |(domain, _)| domain)
}

fn controllable(entity_id: &str) -> bool {
    matches!(domain_of(entity_id), "light" | "switch")
}

fn measured(state: &Value) -> bool {
    let entity_id = state["entity_id"].as_str().unwrap_or_default();
    domain_of(entity_id) == "sensor"
        && matches!(
            state["attributes"]["device_class"].as_str(),
            Some("power" | "energy")
        )
}

/// Hodnota alebo zoznam hodnôt ako zoznam. HA prijíma oboje.
fn list(value: &Value) -> Vec<Value> {
    match value {
        Value::Null => Vec::new(),
        Value::Array(items) => items.clone(),
        other => vec![other.clone()],
    }
}

/// Prvý kľúč, ktorý v konfigurácii je. Novšie HA píše `triggers`, `conditions`
/// a `actions`, staršie `trigger`, `condition` a `action`.
fn section<'a>(config: &'a Value, keys: &[&str]) -> &'a Value {
    keys.iter()
        .map(|key| &config[*key])
        .find(|value| !value.is_null())
        .unwrap_or(&Value::Null)
}

/// Časť, ktorú vlastník v HA vypol (`enabled: false`), HA nevykonáva. Do
/// pravidla preto nepatrí a nie je ani chýbajúca.
fn disabled(part: &Value) -> bool {
    part["enabled"] == false
}

/// Jedna entita s doménou, ktorú Genesis ovláda. Inak dôvod.
fn single_entity(value: &Value) -> Result<String, &'static str> {
    let entities = list(value);
    match entities.as_slice() {
        [] => Err("no_entity"),
        [one] => {
            let entity_id = one.as_str().ok_or("no_entity")?;
            if !entity_id.contains('.') {
                // Novšie HA odkazuje v UI na entitu identifikátorom z registra.
                return Err("entity_registry_reference");
            }
            if !controllable(entity_id) {
                return Err("unsupported_entity");
            }
            Ok(entity_id.to_owned())
        }
        _ => Err("several_entities"),
    }
}

fn power(raw: &Value) -> Option<bool> {
    match raw.as_str()? {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

/// Druh časti, ako ho pomenúva HA. Pri akcii bez služby prvý jej kľúč
/// (`delay`, `choose`, …).
fn kind_of(part: &Value, fallback: &str) -> String {
    [
        "trigger",
        "platform",
        "condition",
        "action",
        "service",
        "type",
    ]
    .iter()
    .find_map(|key| part[*key].as_str())
    .or_else(|| {
        part.as_object()?
            .keys()
            .map(String::as_str)
            .find(|key| !matches!(*key, "alias" | "enabled" | "id" | "continue_on_error"))
    })
    .unwrap_or(fallback)
    .to_owned()
}

fn map_trigger(trigger: &Value) -> Result<Trigger, &'static str> {
    let kind = trigger["trigger"]
        .as_str()
        .or_else(|| trigger["platform"].as_str())
        .unwrap_or_default();
    match kind {
        "state" => {
            for option in ["from", "for", "attribute", "not_from", "not_to"] {
                if !trigger[option].is_null() {
                    return Err("state_trigger_option");
                }
            }
            let entity_id = single_entity(&trigger["entity_id"])?;
            let value = power(&trigger["to"]).ok_or("not_a_power_state")?;
            Ok(Trigger::DeviceState {
                device_id: format!("ha:{entity_id}"),
                capability_id: "power".to_owned(),
                value: Value::Bool(value),
            })
        }
        "device" => {
            let value = match trigger["type"].as_str() {
                Some("turned_on") => true,
                Some("turned_off") => false,
                _ => return Err("unsupported_device_trigger"),
            };
            if !trigger["for"].is_null() {
                return Err("state_trigger_option");
            }
            let entity_id = single_entity(&trigger["entity_id"])?;
            Ok(Trigger::DeviceState {
                device_id: format!("ha:{entity_id}"),
                capability_id: "power".to_owned(),
                value: Value::Bool(value),
            })
        }
        // Genesis má iba jednorazový čas (`at`). Opakovaný čas by sa preložil
        // na pravidlo, ktoré by prebehlo raz.
        "time" | "time_pattern" => Err("recurring_time_trigger"),
        "sun" => Err("sun_trigger"),
        "numeric_state" => Err("numeric_trigger"),
        "template" => Err("template"),
        _ => Err("unsupported_trigger"),
    }
}

fn map_condition(condition: &Value) -> Result<Condition, &'static str> {
    match condition["condition"].as_str().unwrap_or_default() {
        "state" => {
            for option in ["for", "attribute", "match"] {
                if !condition[option].is_null() {
                    return Err("state_condition_option");
                }
            }
            let entity_id = single_entity(&condition["entity_id"])?;
            let states = list(&condition["state"]);
            let [state] = states.as_slice() else {
                return Err("several_states");
            };
            let value = power(state).ok_or("not_a_power_state")?;
            Ok(Condition::StateEquals {
                device_id: format!("ha:{entity_id}"),
                capability_id: "power".to_owned(),
                value: Value::Bool(value),
            })
        }
        "template" => Err("template"),
        _ => Err("unsupported_condition"),
    }
}

/// Akcia ako zoznam `(entita, hodnota)`. Volanie služby na viac entít sú
/// kroky v poradí, v akom ich HA vykoná.
fn map_action(action: &Value) -> Result<Vec<(String, bool)>, &'static str> {
    if let Some(service) = action["action"]
        .as_str()
        .or_else(|| action["service"].as_str())
    {
        let (domain, verb) = service.split_once('.').ok_or("unsupported_service")?;
        let value = match verb {
            "turn_on" => true,
            "turn_off" => false,
            "toggle" => return Err("toggle"),
            _ => return Err("unsupported_service"),
        };
        if !matches!(domain, "light" | "switch" | "homeassistant") {
            return Err("unsupported_service");
        }
        let target = &action["target"];
        for key in ["area_id", "device_id", "floor_id", "label_id"] {
            if !target[key].is_null() || !action["data"][key].is_null() {
                return Err("area_or_device_target");
            }
        }
        // Jas, farba alebo prechod by sa pri preklade stratili.
        if !action["data_template"].is_null()
            || action["data"]
                .as_object()
                .is_some_and(|data| data.keys().any(|key| key != "entity_id"))
        {
            return Err("service_data");
        }
        let entities: Vec<Value> = [
            &target["entity_id"],
            &action["entity_id"],
            &action["data"]["entity_id"],
        ]
        .into_iter()
        .flat_map(list)
        .collect();
        if entities.is_empty() {
            return Err("no_entity");
        }
        return entities
            .iter()
            .map(|entity| {
                let entity_id = single_entity(entity)?;
                if domain != "homeassistant" && domain_of(&entity_id) != domain {
                    return Err("unsupported_service");
                }
                Ok((entity_id, value))
            })
            .collect();
    }
    if action["device_id"].is_string() && action["domain"].is_string() {
        if action.as_object().is_some_and(|fields| {
            fields.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "device_id"
                        | "domain"
                        | "entity_id"
                        | "type"
                        | "metadata"
                        | "alias"
                        | "enabled"
                        | "id"
                        | "continue_on_error"
                )
            })
        }) {
            return Err("service_data");
        }
        let value = match action["type"].as_str() {
            Some("turn_on") => true,
            Some("turn_off") => false,
            Some("toggle") => return Err("toggle"),
            _ => return Err("unsupported_device_action"),
        };
        let entity_id = single_entity(&action["entity_id"])?;
        return Ok(vec![(entity_id, value)]);
    }
    // Oneskorenie, čakanie, vetvenie, scéna, udalosť alebo podmienka v
    // strede akcií: Genesis ich v pravidle nemá.
    Err(if action["condition"].is_null() {
        "unsupported_action"
    } else {
        "inline_condition"
    })
}

/// Preloží automatizáciu na prenosné pravidlo, alebo vráti všetko, čo chýba.
fn translate(automation: &HaAutomation, config: &Value) -> Result<PortableRule, Vec<Missing>> {
    let mut missing = Vec::new();
    fn note(missing: &mut Vec<Missing>, part: String, kind: String, reason: &'static str) {
        missing.push(Missing { part, kind, reason });
    }

    let triggers: Vec<(usize, Value)> = list(section(config, &["triggers", "trigger"]))
        .into_iter()
        .enumerate()
        .filter(|(_, trigger)| !disabled(trigger))
        .collect();
    let trigger = match triggers.as_slice() {
        [] => {
            note(
                &mut missing,
                "triggers".to_owned(),
                "none".to_owned(),
                "no_trigger",
            );
            None
        }
        [(index, trigger)] => match map_trigger(trigger) {
            Ok(mapped) => Some(mapped),
            Err(reason) => {
                note(
                    &mut missing,
                    format!("triggers[{index}]"),
                    kind_of(trigger, "unknown"),
                    reason,
                );
                None
            }
        },
        _ => {
            // Pravidlo Genesis má jeden spúšťač.
            note(
                &mut missing,
                "triggers".to_owned(),
                "several".to_owned(),
                "several_triggers",
            );
            None
        }
    };

    let mut conditions = Vec::new();
    for (index, condition) in list(section(config, &["conditions", "condition"]))
        .into_iter()
        .enumerate()
        .filter(|(_, condition)| !disabled(condition))
    {
        match map_condition(&condition) {
            Ok(mapped) => conditions.push(mapped),
            Err(reason) => note(
                &mut missing,
                format!("conditions[{index}]"),
                kind_of(&condition, "unknown"),
                reason,
            ),
        }
    }
    if conditions.len() > MAX_CONDITIONS {
        note(
            &mut missing,
            "conditions".to_owned(),
            "several".to_owned(),
            "too_many_conditions",
        );
    }

    let mut targets = Vec::new();
    for (index, action) in list(section(config, &["actions", "action"]))
        .into_iter()
        .enumerate()
        .filter(|(_, action)| !disabled(action))
    {
        match map_action(&action) {
            Ok(mapped) => targets.extend(mapped),
            Err(reason) => note(
                &mut missing,
                format!("actions[{index}]"),
                kind_of(&action, "unknown"),
                reason,
            ),
        }
    }
    if targets.is_empty() && missing.iter().all(|item| !item.part.starts_with("actions")) {
        note(
            &mut missing,
            "actions".to_owned(),
            "none".to_owned(),
            "no_action",
        );
    }
    if targets.len() > MAX_STEPS {
        note(
            &mut missing,
            "actions".to_owned(),
            "several".to_owned(),
            "too_many_steps",
        );
    }
    // Režim behu (`single`, `restart`, `queued`, `parallel`) sa neprekladá.
    // Oneskorenia a čakania sa odmietajú vyššie, takže beh je okamžitý a
    // režimy sa správajú rovnako.

    let (Some(trigger), true) = (trigger, missing.is_empty()) else {
        return Err(missing);
    };
    let steps = targets
        .iter()
        .enumerate()
        .map(|(index, (entity_id, value))| Step {
            step_id: format!("step:{}", index + 1),
            device_id: format!("ha:{entity_id}"),
            capability_id: "power".to_owned(),
            operation: "set".to_owned(),
            value: Value::Bool(*value),
            // HA vykoná akcie po poradí.
            depends_on: if index == 0 {
                Vec::new()
            } else {
                vec![format!("step:{index}")]
            },
            required_role: Role::Owner,
            requires_confirmation: false,
            on_failure: FailurePolicy::Stop,
        })
        .collect();
    Ok(PortableRule {
        format_version: 1,
        kind: "rule_plan".to_owned(),
        plan_id: format!("ha:{}", automation.entity_id),
        revision: 1,
        trigger,
        conditions,
        steps,
    })
}

/// Čo pravidlo robí, bez mena a čísel krokov: podľa toho sa hľadá duplicita.
fn behaviour(trigger: &Trigger, conditions: &[Condition], steps: &[Step]) -> String {
    let steps: Vec<(&str, &Value)> = steps
        .iter()
        .map(|step| (step.device_id.as_str(), &step.value))
        .collect();
    json!({
        "trigger": trigger,
        "conditions": conditions,
        "steps": steps,
    })
    .to_string()
}

/// Zostaví náhľad. Nič nezapisuje.
pub fn preview(
    snapshot: &HaSnapshot,
    devices: &[Device],
    registry: &RegistrySnapshot,
    rules: &[Plan],
    sensitive: &[String],
    household_id: &str,
    now: DateTime<Utc>,
) -> MigrationPreview {
    let mut domains: BTreeMap<String, usize> = BTreeMap::new();
    let mut measured_domains = BTreeSet::new();
    let mut mapped = Vec::new();
    for state in &snapshot.states {
        let Some(entity_id) = state["entity_id"].as_str() else {
            continue;
        };
        *domains.entry(domain_of(entity_id).to_owned()).or_default() += 1;
        if measured(state) {
            measured_domains.insert(domain_of(entity_id).to_owned());
        }
        if controllable(entity_id) {
            let device_id = format!("ha:{entity_id}");
            mapped.push(DeviceMapping {
                hardware_ref: registry.hardware_ref_of_device.get(&device_id).cloned(),
                safety_critical: sensitive.contains(&device_id),
                name: state["attributes"]["friendly_name"]
                    .as_str()
                    .unwrap_or(entity_id)
                    .to_owned(),
                entity_id: entity_id.to_owned(),
                device_id,
                capability_id: "power",
            });
        }
    }
    mapped.sort_by(|left, right| left.device_id.cmp(&right.device_id));
    let domains: Vec<DomainSummary> = domains
        .into_iter()
        .map(|(domain, entities)| DomainSummary {
            genesis_capability: if matches!(domain.as_str(), "light" | "switch") {
                "power"
            } else if measured_domains.contains(&domain) {
                "energy_measurement"
            } else {
                "none"
            },
            domain,
            entities,
        })
        .collect();

    let mut by_hardware: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for device in &mapped {
        if let Some(hardware) = &device.hardware_ref {
            by_hardware
                .entry(hardware.as_str())
                .or_default()
                .push(device.device_id.clone());
        }
    }
    let device_duplicates: Vec<DeviceDuplicate> = by_hardware
        .into_iter()
        .filter(|(_, ids)| ids.len() > 1)
        .map(|(hardware, device_ids)| DeviceDuplicate {
            hardware_ref: hardware.to_owned(),
            device_ids,
        })
        .collect();

    let existing: BTreeMap<String, &str> = rules
        .iter()
        .map(|plan| {
            (
                behaviour(&plan.trigger, &plan.conditions, &plan.steps),
                plan.plan_id.as_str(),
            )
        })
        .collect();
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let actor = PlanActor {
        actor_type: crate::ledger::ActorType::User,
        actor_id: "ha-migration".to_owned(),
    };
    let mut automations = Vec::new();
    for automation in &snapshot.automations {
        let mut mapping = AutomationMapping {
            entity_id: automation.entity_id.clone(),
            name: automation.name.clone(),
            enabled: automation.enabled,
            status: "config_unavailable",
            rule: None,
            missing: Vec::new(),
            duplicate_of: None,
            fingerprint: automation
                .config
                .as_ref()
                .map(|config| fingerprint(&automation.entity_id, config)),
        };
        let Some(config) = &automation.config else {
            automations.push(mapping);
            continue;
        };
        // Automatizácie, ktoré si v HA vytvára a maže server Elysium
        // (strážca reštrikcie, relock). Presun by ich vypol a reštrikcia by
        // prestala platiť, preto sa nepresúvajú, ani keby sa dali preložiť.
        if automation.entity_id.starts_with("automation.elysium_")
            || config["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("elysium_"))
        {
            mapping.status = "not_importable";
            mapping.missing.push(Missing {
                part: "automation".to_owned(),
                kind: "elysium".to_owned(),
                reason: "managed_by_elysium",
            });
            automations.push(mapping);
            continue;
        }
        match translate(automation, config) {
            Err(missing) => {
                mapping.status = "not_importable";
                mapping.missing = missing;
            }
            Ok(rule) => {
                // Pravidlo musí prejsť tou istou kontrolou ako ručný import a
                // všetky jeho zariadenia musia byť v inventári Genesis.
                let checked =
                    rule_portability::preview(rule.clone(), household_id, actor.clone(), devices);
                let sensitive_step = rule
                    .steps
                    .iter()
                    .position(|step| sensitive.contains(&step.device_id));
                match checked {
                    Err(_) => {
                        mapping.status = "not_importable";
                        mapping.missing.push(Missing {
                            part: "rule".to_owned(),
                            kind: "rule_plan".to_owned(),
                            reason: "invalid_rule",
                        });
                    }
                    Ok(checked) if !checked.missing_devices.is_empty() => {
                        mapping.status = "not_importable";
                        for device_id in checked.missing_devices {
                            mapping.missing.push(Missing {
                                part: "devices".to_owned(),
                                kind: device_id,
                                reason: "device_not_in_genesis",
                            });
                        }
                    }
                    // Pravidlo, ktoré by prepínalo citlivé zariadenie, by
                    // Genesis pri každom spustení odmietla.
                    Ok(_) if sensitive_step.is_some() => {
                        mapping.status = "not_importable";
                        mapping.missing.push(Missing {
                            part: format!("actions[{}]", sensitive_step.unwrap_or_default()),
                            kind: rule.steps[sensitive_step.unwrap_or_default()]
                                .device_id
                                .clone(),
                            reason: "safety_critical_device",
                        });
                    }
                    Ok(_) => {
                        let key = behaviour(&rule.trigger, &rule.conditions, &rule.steps);
                        if let Some(plan_id) = existing.get(&key) {
                            mapping.status = "duplicate";
                            mapping.duplicate_of = Some((*plan_id).to_owned());
                        } else if let Some(other) = seen.get(&key) {
                            mapping.status = "duplicate";
                            mapping.duplicate_of = Some(other.clone());
                        } else {
                            mapping.status = "importable";
                            seen.insert(key, automation.entity_id.clone());
                        }
                        mapping.rule = Some(rule);
                    }
                }
            }
        }
        automations.push(mapping);
    }

    let count = |status: &str| {
        automations
            .iter()
            .filter(|automation| automation.status == status)
            .count()
    };
    MigrationPreview {
        preview: true,
        generated_at: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        summary: Summary {
            entities: snapshot.states.len(),
            controllable_entities: mapped.len(),
            device_duplicates: device_duplicates.len(),
            automations: automations.len(),
            importable: count("importable"),
            not_importable: count("not_importable"),
            duplicate: count("duplicate"),
            config_unavailable: count("config_unavailable"),
        },
        domains,
        devices: mapped,
        device_duplicates,
        automations,
        automations_truncated: snapshot.truncated,
        registry_partial: registry.partial,
    }
}

/// Čo sa stalo s automatizáciou v HA po pokuse ju zapnúť alebo vypnúť.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Switch {
    /// HA potvrdil volanie a automatizácia má nový stav.
    Applied,
    /// Volanie do HA nedošlo alebo ho HA odmietol; stav je pôvodný.
    NotApplied(&'static str),
    /// Volanie odišlo, ale nový stav sa nedá dokázať.
    Unknown,
}

/// Zapnutie alebo vypnutie trvá najviac toľko, potom je výsledok `Unknown`.
const SWITCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Zapne alebo vypne automatizáciu v HA a stav overí novým čítaním.
pub async fn set_automation(config: &HaConfig, entity_id: &str, enabled: bool) -> Switch {
    let mut sent = false;
    let result = tokio::time::timeout(
        SWITCH_TIMEOUT,
        switch_session(config, entity_id, enabled, &mut sent),
    )
    .await;
    match result {
        Ok(outcome) => outcome,
        // Kým volanie neodišlo, HA sa nezmenil.
        Err(_) if !sent => Switch::NotApplied("ha_unavailable"),
        Err(_) => Switch::Unknown,
    }
}

async fn switch_session(
    config: &HaConfig,
    entity_id: &str,
    enabled: bool,
    sent: &mut bool,
) -> Switch {
    let Ok((mut socket, _)) = connect_async(&config.websocket_url).await else {
        return Switch::NotApplied("ha_unavailable");
    };
    if !matches!(next_json(&mut socket).await, Ok(message) if message["type"] == "auth_required") {
        return Switch::NotApplied("ha_unavailable");
    }
    if send_json(
        &mut socket,
        json!({"type": "auth", "access_token": config.token}),
    )
    .await
    .is_err()
    {
        return Switch::NotApplied("ha_unavailable");
    }
    if !matches!(next_json(&mut socket).await, Ok(message) if message["type"] == "auth_ok") {
        return Switch::NotApplied("ha_refused");
    }
    let service = if enabled { "turn_on" } else { "turn_off" };
    if send_json(
        &mut socket,
        json!({
            "id": 2,
            "type": "call_service",
            "domain": "automation",
            "service": service,
            "target": {"entity_id": entity_id},
        }),
    )
    .await
    .is_err()
    {
        return Switch::NotApplied("ha_unavailable");
    }
    *sent = true;
    loop {
        let Ok(message) = next_json(&mut socket).await else {
            return Switch::Unknown;
        };
        if message["type"] != "result" || message["id"] != 2 {
            continue;
        }
        if message["success"] != true {
            return Switch::NotApplied("ha_refused");
        }
        break;
    }
    if send_json(&mut socket, json!({"id": 3, "type": "get_states"}))
        .await
        .is_err()
    {
        return Switch::Unknown;
    }
    let expected = if enabled { "on" } else { "off" };
    loop {
        let Ok(message) = next_json(&mut socket).await else {
            return Switch::Unknown;
        };
        if message["type"] != "result" || message["id"] != 3 {
            continue;
        }
        let state = message["result"].as_array().and_then(|states| {
            states
                .iter()
                .find(|state| state["entity_id"] == entity_id)
                .and_then(|state| state["state"].as_str())
        });
        let _ = socket.close(None).await;
        return if state == Some(expected) {
            Switch::Applied
        } else {
            Switch::Unknown
        };
    }
}

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS ha_migrations (
       move_id TEXT PRIMARY KEY,
       household_id TEXT NOT NULL,
       entity_id TEXT NOT NULL,
       plan_id TEXT NOT NULL,
       revision INTEGER NOT NULL,
       fingerprint TEXT NOT NULL,
       state TEXT NOT NULL,
       reason TEXT,
       moved_at TEXT NOT NULL,
       moved_by TEXT NOT NULL,
       returned_at TEXT,
       returned_by TEXT
     );
     CREATE UNIQUE INDEX IF NOT EXISTS ha_migrations_one_active
       ON ha_migrations(household_id, entity_id) WHERE state IN ('moving', 'moved');";

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Presun jednej automatizácie.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Move {
    pub move_id: String,
    pub entity_id: String,
    pub plan_id: String,
    pub revision: u64,
    /// `moving` (pravidlo schválené, HA sa ešte nevypol), `moved`,
    /// `move_failed` (HA sa nevypol a pravidlo sa zrušilo) alebo `returned`.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub moved_at: String,
    pub moved_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returned_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returned_by: Option<String>,
}

fn move_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Move> {
    Ok(Move {
        move_id: row.get(0)?,
        entity_id: row.get(1)?,
        plan_id: row.get(2)?,
        revision: row.get::<_, i64>(3)? as u64,
        state: row.get(4)?,
        reason: row.get(5)?,
        moved_at: row.get(6)?,
        moved_by: row.get(7)?,
        returned_at: row.get(8)?,
        returned_by: row.get(9)?,
    })
}

const MOVE_COLUMNS: &str = "move_id, entity_id, plan_id, revision, state, reason, moved_at, \
     moved_by, returned_at, returned_by";

/// Zapíše začiatok presunu, keď je pravidlo schválené a HA ešte nevypnutý.
#[allow(clippy::too_many_arguments)]
pub fn begin_move(
    ledger: &Ledger,
    household_id: &str,
    entity_id: &str,
    plan_id: &str,
    revision: u64,
    fingerprint: &str,
    moved_by: &str,
    now: DateTime<Utc>,
) -> Result<String, LedgerError> {
    let move_id = format!("ha-move:{}", Uuid::new_v4());
    ledger.connection().execute(
        "INSERT INTO ha_migrations
           (move_id, household_id, entity_id, plan_id, revision, fingerprint, state, moved_at, moved_by)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'moving', ?7, ?8)",
        params![
            move_id,
            household_id,
            entity_id,
            plan_id,
            revision as i64,
            fingerprint,
            stamp(now),
            moved_by
        ],
    )?;
    Ok(move_id)
}

/// Výsledok presunu: `moved` alebo `move_failed`, s dôvodom.
pub fn settle_move(
    ledger: &Ledger,
    move_id: &str,
    state: &str,
    reason: Option<&str>,
) -> Result<(), LedgerError> {
    ledger.connection().execute(
        "UPDATE ha_migrations SET state = ?2, reason = ?3 WHERE move_id = ?1",
        params![move_id, state, reason],
    )?;
    Ok(())
}

/// Automatizácia sa vrátila do HA.
pub fn settle_return(
    ledger: &Ledger,
    move_id: &str,
    returned_by: &str,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    ledger.connection().execute(
        "UPDATE ha_migrations SET state = 'returned', reason = NULL, returned_at = ?2, returned_by = ?3
         WHERE move_id = ?1",
        params![move_id, stamp(now), returned_by],
    )?;
    Ok(())
}

/// Platný presun automatizácie (`moving` alebo `moved`).
pub fn active_move(
    ledger: &Ledger,
    household_id: &str,
    entity_id: &str,
) -> Result<Option<Move>, LedgerError> {
    Ok(ledger
        .connection()
        .query_row(
            &format!(
                "SELECT {MOVE_COLUMNS} FROM ha_migrations
                 WHERE household_id = ?1 AND entity_id = ?2 AND state IN ('moving', 'moved')"
            ),
            params![household_id, entity_id],
            move_from_row,
        )
        .optional()?)
}

/// Posledných 200 presunov, najnovší prvý.
pub fn moves(ledger: &Ledger, household_id: &str) -> Result<Vec<Move>, LedgerError> {
    let mut statement = ledger.connection().prepare(&format!(
        "SELECT {MOVE_COLUMNS} FROM ha_migrations WHERE household_id = ?1
         ORDER BY moved_at DESC, rowid DESC LIMIT 200"
    ))?;
    let rows = statement
        .query_map([household_id], move_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ha::{Availability, StateSource};

    const HOME: &str = "pilot-home";

    fn device(id: &str) -> Device {
        Device {
            device_id: id.to_owned(),
            provider: "home_assistant",
            provider_device_ref: id.trim_start_matches("ha:").to_owned(),
            name: id.to_owned(),
            capability_id: "power",
            capability_type: "switch",
            writable: true,
            power: Some(false),
            observed_at: None,
            received_at: "2026-12-07T12:00:00Z".to_owned(),
            state_source: StateSource::HaSnapshot,
            availability: Availability::Online,
        }
    }

    fn state(entity_id: &str, attributes: Value) -> Value {
        json!({"entity_id": entity_id, "state": "on", "attributes": attributes})
    }

    fn automation(entity_id: &str, config: Option<Value>) -> HaAutomation {
        HaAutomation {
            entity_id: entity_id.to_owned(),
            name: entity_id.to_owned(),
            enabled: true,
            config,
        }
    }

    /// Dvere zapnú svetlo na verande aj v obývačke, keď je obývačka tmavá.
    fn porch(new_style: bool) -> Value {
        if new_style {
            json!({
                "mode": "single",
                "triggers": [{"trigger": "state", "entity_id": "switch.door", "to": "on"}],
                "conditions": [{"condition": "state", "entity_id": "light.living", "state": "off"}],
                "actions": [{"action": "light.turn_on", "target": {"entity_id": ["light.porch", "light.living"]}}]
            })
        } else {
            json!({
                "trigger": {"platform": "state", "entity_id": ["switch.door"], "to": "on"},
                "condition": [{"condition": "state", "entity_id": "light.living", "state": ["off"]}],
                "action": [
                    {"service": "light.turn_on", "entity_id": "light.porch"},
                    {"service": "homeassistant.turn_on", "data": {"entity_id": "light.living"}}
                ]
            })
        }
    }

    fn home() -> (HaSnapshot, Vec<Device>, RegistrySnapshot, Vec<Plan>) {
        let states = vec![
            state("light.living", json!({"friendly_name": "Obývačka"})),
            state("light.porch", json!({})),
            state("switch.door", json!({})),
            state("switch.boiler", json!({})),
            state("switch.heater", json!({})),
            state("light.garage", json!({})),
            state("climate.house", json!({})),
            state("sensor.boiler_power", json!({"device_class": "power"})),
            state("sensor.outside", json!({"device_class": "temperature"})),
        ];
        let devices = [
            "ha:light.living",
            "ha:light.porch",
            "ha:switch.door",
            "ha:switch.boiler",
            "ha:switch.heater",
        ]
        .into_iter()
        .map(device)
        .collect();
        let mut registry = RegistrySnapshot::default();
        for (id, hardware) in [
            ("ha:light.porch", "ha:hw-porch"),
            ("ha:switch.door", "ha:hw-porch"),
            ("ha:light.living", "ha:hw-living"),
        ] {
            registry
                .hardware_ref_of_device
                .insert(id.to_owned(), hardware.to_owned());
        }
        let existing: Plan = serde_json::from_value(json!({
            "schema_version": "1.0", "kind": "rule_plan", "household_id": HOME,
            "plan_id": "plan:boiler-off", "revision": 3,
            "actor": {"actor_type": "user", "actor_id": "pilot-owner"},
            "trigger": {"type": "device_state", "device_id": "ha:light.living", "capability_id": "power", "value": false},
            "conditions": [],
            "steps": [{"step_id": "step:x", "device_id": "ha:switch.boiler", "capability_id": "power",
                       "operation": "set", "value": false, "depends_on": [], "required_role": "owner",
                       "requires_confirmation": false, "on_failure": "stop"}]
        }))
        .unwrap();
        let automations = vec![
            automation("automation.a_porch", Some(porch(true))),
            automation("automation.b_porch_again", Some(porch(false))),
            automation(
                "automation.c_evening",
                Some(json!({
                    "trigger": [{"platform": "time", "at": "20:00:00"}],
                    "action": [
                        {"service": "light.turn_on", "target": {"entity_id": "light.living"}, "data": {"brightness_pct": 40}},
                        {"delay": "00:05:00"},
                        {"service": "light.toggle", "target": {"entity_id": "light.porch"}}
                    ]
                })),
            ),
            automation(
                "automation.d_heater",
                Some(json!({
                    "triggers": [{"trigger": "state", "entity_id": "light.living", "to": "on"}],
                    "actions": [{"action": "switch.turn_on", "target": {"entity_id": "switch.heater"}}]
                })),
            ),
            automation("automation.e_unreadable", None),
            automation(
                "automation.f_boiler",
                Some(json!({
                    // Zariadenie z UI a druhý, vypnutý spúšťač.
                    "triggers": [
                        {"trigger": "device", "device_id": "dev-1", "domain": "light", "entity_id": "light.living", "type": "turned_off"},
                        {"trigger": "time", "at": "06:00:00", "enabled": false}
                    ],
                    "actions": [{"device_id": "dev-2", "domain": "switch", "entity_id": "switch.boiler", "type": "turn_off"}]
                })),
            ),
            automation(
                "automation.g_garage",
                Some(json!({
                    "triggers": [{"trigger": "state", "entity_id": "switch.door", "to": "off"}],
                    "actions": [{"action": "light.turn_off", "target": {"entity_id": "light.garage"}}]
                })),
            ),
            automation(
                "automation.elysium_goal_x",
                Some(json!({
                    "id": "elysium_guard_1",
                    "triggers": [{"trigger": "state", "entity_id": "switch.door", "to": "on"}],
                    "actions": [{"action": "switch.turn_off", "target": {"entity_id": "switch.door"}}]
                })),
            ),
            automation(
                "automation.h_registry",
                Some(json!({
                    "triggers": [{"trigger": "state", "entity_id": "5f2c0e1b9a", "to": "on"}],
                    "actions": [{"action": "light.turn_off", "target": {"entity_id": "light.porch"}}]
                })),
            ),
        ];
        (
            HaSnapshot {
                states,
                automations,
                truncated: false,
            },
            devices,
            registry,
            vec![existing],
        )
    }

    fn run() -> MigrationPreview {
        let (snapshot, devices, registry, rules) = home();
        preview(
            &snapshot,
            &devices,
            &registry,
            &rules,
            &["ha:switch.heater".to_owned()],
            HOME,
            DateTime::parse_from_rfc3339("2026-12-07T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        )
    }

    fn find<'a>(preview: &'a MigrationPreview, entity_id: &str) -> &'a AutomationMapping {
        preview
            .automations
            .iter()
            .find(|automation| automation.entity_id == entity_id)
            .unwrap()
    }

    #[test]
    fn a_simple_automation_becomes_the_same_rule_and_its_copy_is_a_duplicate() {
        let preview = run();
        assert!(preview.preview);
        let porch = find(&preview, "automation.a_porch");
        assert_eq!(porch.status, "importable");
        let rule = porch.rule.as_ref().unwrap();
        assert_eq!(rule.plan_id, "ha:automation.a_porch");
        assert!(matches!(
            &rule.trigger,
            Trigger::DeviceState { device_id, value, .. }
                if device_id == "ha:switch.door" && *value == Value::Bool(true)
        ));
        assert_eq!(rule.conditions.len(), 1);
        let steps: Vec<_> = rule
            .steps
            .iter()
            .map(|step| {
                (
                    step.device_id.as_str(),
                    step.value.clone(),
                    step.depends_on.clone(),
                )
            })
            .collect();
        assert_eq!(
            steps,
            [
                ("ha:light.porch", Value::Bool(true), vec![]),
                (
                    "ha:light.living",
                    Value::Bool(true),
                    vec!["step:1".to_owned()]
                ),
            ]
        );
        // Tá istá automatizácia v starom zápise robí to isté.
        let again = find(&preview, "automation.b_porch_again");
        assert_eq!(again.status, "duplicate");
        assert_eq!(again.duplicate_of.as_deref(), Some("automation.a_porch"));

        // Automatizácia, ktorú Genesis už má ako pravidlo, aj s vypnutým
        // druhým spúšťačom a zápisom zariadenia z UI.
        let boiler = find(&preview, "automation.f_boiler");
        assert_eq!(boiler.status, "duplicate");
        assert_eq!(boiler.duplicate_of.as_deref(), Some("plan:boiler-off"));
    }

    #[test]
    fn nothing_is_translated_halfway_and_every_missing_part_is_named() {
        let preview = run();
        let evening = find(&preview, "automation.c_evening");
        assert_eq!(evening.status, "not_importable");
        assert!(evening.rule.is_none());
        let missing: Vec<_> = evening
            .missing
            .iter()
            .map(|item| (item.part.as_str(), item.kind.as_str(), item.reason))
            .collect();
        assert_eq!(
            missing,
            [
                ("triggers[0]", "time", "recurring_time_trigger"),
                ("actions[0]", "light.turn_on", "service_data"),
                ("actions[1]", "delay", "unsupported_action"),
                ("actions[2]", "light.toggle", "toggle"),
            ]
        );

        let heater = find(&preview, "automation.d_heater");
        assert_eq!(heater.status, "not_importable");
        assert_eq!(heater.missing[0].reason, "safety_critical_device");
        assert_eq!(heater.missing[0].kind, "ha:switch.heater");

        let garage = find(&preview, "automation.g_garage");
        assert_eq!(garage.missing[0].reason, "device_not_in_genesis");
        assert_eq!(garage.missing[0].kind, "ha:light.garage");

        let registry = find(&preview, "automation.h_registry");
        assert_eq!(registry.missing[0].reason, "entity_registry_reference");

        let unreadable = find(&preview, "automation.e_unreadable");
        assert_eq!(unreadable.status, "config_unavailable");

        // Automatizáciu Elysium by šlo preložiť, ale nepresúva sa.
        let elysium = find(&preview, "automation.elysium_goal_x");
        assert_eq!(elysium.status, "not_importable");
        assert_eq!(elysium.missing[0].reason, "managed_by_elysium");
        assert!(elysium.rule.is_none());

        assert_eq!(
            (
                preview.summary.automations,
                preview.summary.importable,
                preview.summary.duplicate,
                preview.summary.not_importable,
                preview.summary.config_unavailable
            ),
            (9, 1, 2, 5, 1)
        );
    }

    #[test]
    fn a_move_is_recorded_once_and_its_fingerprint_follows_the_config() {
        let ledger = Ledger::open(":memory:").unwrap();
        let at = |raw: &str| {
            DateTime::parse_from_rfc3339(raw)
                .unwrap()
                .with_timezone(&Utc)
        };
        let config = porch(true);
        let print = fingerprint("automation.a_porch", &config);
        assert_eq!(print.len(), 32);
        assert_eq!(print, fingerprint("automation.a_porch", &config));
        assert_ne!(print, fingerprint("automation.a_porch", &porch(false)));
        assert_ne!(print, fingerprint("automation.b_porch", &config));

        let move_id = begin_move(
            &ledger,
            HOME,
            "automation.a_porch",
            "ha:automation.a_porch",
            1,
            &print,
            "owner",
            at("2026-12-07T12:00:00Z"),
        )
        .unwrap();
        // Jedna automatizácia nemá dva platné presuny naraz.
        assert!(begin_move(
            &ledger,
            HOME,
            "automation.a_porch",
            "ha:automation.a_porch",
            1,
            &print,
            "owner",
            at("2026-12-07T12:01:00Z"),
        )
        .is_err());
        settle_move(&ledger, &move_id, "moved", None).unwrap();
        let active = active_move(&ledger, HOME, "automation.a_porch")
            .unwrap()
            .unwrap();
        assert_eq!((active.state.as_str(), active.revision), ("moved", 1));

        settle_return(&ledger, &move_id, "owner", at("2026-12-07T13:00:00Z")).unwrap();
        assert_eq!(
            active_move(&ledger, HOME, "automation.a_porch").unwrap(),
            None
        );
        let again = begin_move(
            &ledger,
            HOME,
            "automation.a_porch",
            "ha:automation.a_porch",
            1,
            &print,
            "owner",
            at("2026-12-07T14:00:00Z"),
        )
        .unwrap();
        let history = moves(&ledger, HOME).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].move_id, again);
        assert_eq!(history[0].state, "moving");
        assert_eq!(history[1].state, "returned");
        assert_eq!(
            history[1].returned_at.as_deref(),
            Some("2026-12-07T13:00:00Z")
        );
    }

    #[test]
    fn the_inventory_shows_what_genesis_controls_measures_and_duplicates() {
        let preview = run();
        let domains: Vec<_> = preview
            .domains
            .iter()
            .map(|domain| {
                (
                    domain.domain.as_str(),
                    domain.entities,
                    domain.genesis_capability,
                )
            })
            .collect();
        assert_eq!(
            domains,
            [
                ("climate", 1, "none"),
                ("light", 3, "power"),
                ("sensor", 2, "energy_measurement"),
                ("switch", 3, "power"),
            ]
        );
        assert_eq!(preview.summary.controllable_entities, 6);
        let living = preview
            .devices
            .iter()
            .find(|device| device.device_id == "ha:light.living")
            .unwrap();
        assert_eq!(living.name, "Obývačka");
        assert!(preview
            .devices
            .iter()
            .any(|device| device.device_id == "ha:switch.heater" && device.safety_critical));
        assert_eq!(
            preview.device_duplicates,
            [DeviceDuplicate {
                hardware_ref: "ha:hw-porch".to_owned(),
                device_ids: vec!["ha:light.porch".to_owned(), "ha:switch.door".to_owned()],
            }]
        );
    }
}
