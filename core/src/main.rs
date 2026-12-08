use std::{
    collections::BTreeMap,
    env,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use axum::{
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{Html, Response},
    routing::get,
    Json, Router,
};
use chrono::{DateTime, Utc};
use genesis_core::{
    adapter_health, alerts, backup,
    behavior_channel::{self, BehaviorChannel, SignedRequest},
    behavior_decision::{BehaviorDecision, Operation},
    dependency_graph, energy, energy_plan, energy_run, explain,
    grant::{self, AccessState},
    guest_grant,
    ha::{self, HaConfig, Inventory, Link, LinkState, LinkStatus, Registry, RegistrySnapshot},
    ha_command::{self, ExecutionError},
    ha_migration,
    identity::{self, Role},
    ledger::{Actor, ActorType, CommandRequest, Ledger, LedgerError, Snapshot, Status},
    physical_identity, plan_exec, plan_preview, plan_run, privacy, proactive,
    rule_plan::{self, FailurePolicy, Plan, Rejection},
    rule_portability::{self, PortableRule},
    rule_simulation,
    rule_trigger::{self, RuleTrigger, Trigger},
    shelly, support_access, upgrade, voice, voice_memory, voice_session,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use subtle::ConstantTimeEq;
use tokio::sync::{mpsc, Mutex};
use tower_http::services::ServeDir;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

struct Config {
    bind_addr: SocketAddr,
    log_filter: EnvFilter,
    ledger_path: PathBuf,
    read_token: Option<String>,
    write_token: Option<String>,
    member_token: Option<String>,
    guest_token: Option<String>,
    household_id: String,
    sensitive_devices: Vec<String>,
    backup_dir: Option<PathBuf>,
    /// Meno zálohy, ktorou sa má pri štarte nahradiť nepoužiteľná databáza.
    restore_backup: Option<String>,
    /// Verzia app z obrazu (`GENESIS_APP_VERSION`), inak verzia crate.
    app_version: String,
    panel_dir: Option<PathBuf>,
    panel_index: Option<Arc<String>>,
}

impl Config {
    fn from_env() -> Result<Self, String> {
        let mut config = Self::from_values(
            env::var("GENESIS_BIND_ADDR").ok().as_deref(),
            env::var("GENESIS_LOG").ok().as_deref(),
        )?;
        config.ledger_path = env::var_os("GENESIS_LEDGER_PATH")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("./genesis-ledger.sqlite3"));
        config.read_token = env::var("GENESIS_READ_TOKEN").ok();
        config.write_token = env::var("GENESIS_WRITE_TOKEN").ok();
        config.member_token = env::var("GENESIS_MEMBER_TOKEN")
            .ok()
            .filter(|token| !token.is_empty());
        config.guest_token = env::var("GENESIS_GUEST_TOKEN")
            .ok()
            .filter(|token| !token.is_empty());
        config.household_id =
            env::var("GENESIS_HOUSEHOLD_ID").unwrap_or_else(|_| "pilot-home".to_owned());
        config.panel_dir = env::var_os("GENESIS_PANEL_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        if config
            .panel_dir
            .as_ref()
            .is_some_and(|dir| !dir.join("index.html").is_file())
        {
            return Err("GENESIS_PANEL_DIR must contain index.html".to_owned());
        }
        config.panel_index = config
            .panel_dir
            .as_ref()
            .map(|dir| {
                std::fs::read_to_string(dir.join("index.html"))
                    .map(Arc::new)
                    .map_err(|error| format!("cannot read Genesis panel index.html: {error}"))
            })
            .transpose()?;
        if config
            .panel_index
            .as_ref()
            .is_some_and(|html| !html.contains("<base href=\"/\">"))
        {
            return Err("Genesis panel index.html must contain <base href=\"/\">".to_owned());
        }
        config.backup_dir = env::var_os("GENESIS_BACKUP_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        config.restore_backup = env::var("GENESIS_RESTORE_BACKUP")
            .ok()
            .filter(|value| !value.is_empty());
        if let Some(version) = env::var("GENESIS_APP_VERSION")
            .ok()
            .filter(|value| !value.is_empty())
        {
            config.app_version = version;
        }
        config.sensitive_devices = parse_sensitive_devices(
            env::var("GENESIS_SENSITIVE_DEVICES")
                .unwrap_or_default()
                .as_str(),
        )?;
        if config
            .read_token
            .as_ref()
            .is_some_and(|token| token.len() < 32)
        {
            return Err("GENESIS_READ_TOKEN must have at least 32 characters".to_owned());
        }
        if config
            .write_token
            .as_ref()
            .is_some_and(|token| token.len() < 32)
        {
            return Err("GENESIS_WRITE_TOKEN must have at least 32 characters".to_owned());
        }
        for (name, token) in [
            ("GENESIS_MEMBER_TOKEN", &config.member_token),
            ("GENESIS_GUEST_TOKEN", &config.guest_token),
        ] {
            if token.as_ref().is_some_and(|value| value.len() < 32) {
                return Err(format!("{name} must have at least 32 characters"));
            }
        }
        let tokens = [
            config.read_token.as_deref(),
            config.write_token.as_deref(),
            config.member_token.as_deref(),
            config.guest_token.as_deref(),
        ];
        for left in 0..tokens.len() {
            for right in (left + 1)..tokens.len() {
                if tokens[left].is_some() && tokens[left] == tokens[right] {
                    return Err("Genesis access tokens must be distinct".to_owned());
                }
            }
        }
        if config.household_id.is_empty() || config.household_id.len() > 128 {
            return Err("GENESIS_HOUSEHOLD_ID must have 1-128 characters".to_owned());
        }
        Ok(config)
    }

    fn from_values(bind_addr: Option<&str>, log_filter: Option<&str>) -> Result<Self, String> {
        let bind_addr = bind_addr
            .unwrap_or("127.0.0.1:8080")
            .parse()
            .map_err(|_| "GENESIS_BIND_ADDR must be a valid IP address and port".to_owned())?;
        let log_filter = EnvFilter::try_new(log_filter.unwrap_or("genesis_core=info"))
            .map_err(|_| "GENESIS_LOG must be a valid tracing filter".to_owned())?;
        Ok(Self {
            bind_addr,
            log_filter,
            ledger_path: PathBuf::from("./genesis-ledger.sqlite3"),
            read_token: None,
            write_token: None,
            member_token: None,
            guest_token: None,
            household_id: "pilot-home".to_owned(),
            sensitive_devices: Vec::new(),
            backup_dir: None,
            restore_backup: None,
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            panel_dir: None,
            panel_index: None,
        })
    }
}

/// Zariadenia, ktoré prevádzkovateľ označil za citlivé. Genesis nevie, čo je za
/// zásuvkou; vie to ten, kto ju zapojil.
fn parse_sensitive_devices(raw: &str) -> Result<Vec<String>, String> {
    let mut devices = Vec::new();
    for entry in raw
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
    {
        if !valid_opaque_id(entry) {
            return Err(
                "GENESIS_SENSITIVE_DEVICES must be a comma-separated list of device ids".to_owned(),
            );
        }
        devices.push(entry.to_owned());
    }
    Ok(devices)
}

/// Rovnaké pravidlo pre identifikátor, aké prijme ledger. Čo by neprešlo tam,
/// nemá zmysel pustiť ani sem.
fn valid_opaque_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

#[derive(Clone)]
struct AppState {
    inventory: Inventory,
    read_token: Option<String>,
    write_token: Option<String>,
    member_token: Option<String>,
    guest_token: Option<String>,
    household_id: String,
    sensitive_devices: Arc<Vec<String>>,
    backup_dir: Option<Arc<PathBuf>>,
    app_version: Arc<str>,
    panel_dir: Option<PathBuf>,
    panel_index: Option<Arc<String>>,
    ledger: Arc<Mutex<Ledger>>,
    ha_config: Option<HaConfig>,
    ha_link: Link,
    ha_registry: Registry,
    behavior_channel: Option<Arc<BehaviorChannel>>,
    /// Identita tejto jednotky. Keď je nastavená, rozhodnutie adresované inej
    /// jednotke tej istej domácnosti sa odmietne.
    central_unit_id: Option<String>,
    /// Spojenia so spárovanými zariadeniami Shelly (ELYSIUM-476).
    shelly: shelly::Adapter,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewCommand {
    household_id: String,
    device_id: String,
    value: bool,
    idempotency_key: String,
    correlation_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPlanRun {
    run_id: String,
    plan: Plan,
    /// From `POST /v1/plans/preview`, for a plan with a sensitive step.
    #[serde(default)]
    confirmation_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanPreviewInput {
    plan: Plan,
}

fn app(state: AppState) -> Router {
    let panel_dir = state.panel_dir.clone();
    let mut router = Router::new()
        .route("/health", get(health))
        .route("/v1/me", get(me))
        .route("/v1/devices", get(devices))
        .route("/v1/contracts/1.0/devices", get(contract_devices))
        .route("/v1/contracts/1.0/capabilities", get(contract_capabilities))
        .route("/v1/contracts/1.0/household", get(contract_household))
        .route("/v1/contracts/1.0/observations", get(contract_observations))
        .route("/v1/contracts/1.0/commands", get(contract_commands))
        .route("/v1/devices/{device_id}/explanation", get(explain_device))
        .route("/v1/timeline", get(timeline))
        .route("/v1/inventory", get(inventory))
        .route("/v1/dependencies", get(dependencies))
        .route(
            "/v1/device-identity/proposals",
            get(device_identity_proposals),
        )
        .route(
            "/v1/device-identity/merge",
            axum::routing::post(merge_device_identity),
        )
        .route("/v1/commands", get(list_commands).post(create_command))
        .route("/v1/commands/{command_id}", get(get_command))
        .route(
            "/v1/rule-triggers",
            axum::routing::post(register_rule_trigger),
        )
        .route("/v1/rule-fires", get(list_rule_fires))
        .route("/v1/plans/export", axum::routing::post(export_rule))
        .route(
            "/v1/plans/import/preview",
            axum::routing::post(preview_import),
        )
        .route("/v1/plans/simulate", axum::routing::post(simulate_rules))
        .route("/v1/plans/preview", axum::routing::post(preview_plan))
        .route("/v1/plans/run", axum::routing::post(run_manual_plan))
        .route("/v1/plans/runs/{run_id}", get(get_plan_run))
        .route("/v1/plans/approve", axum::routing::post(approve_plan))
        .route(
            "/v1/plans/incidents/{incident_id}/resolve",
            axum::routing::post(resolve_plan_incident),
        )
        .route("/v1/diagnostics", get(diagnostics))
        .route(
            "/v1/support/access",
            axum::routing::post(issue_support_access),
        )
        .route(
            "/v1/support/access/{access_id}",
            axum::routing::delete(revoke_support_access),
        )
        .route("/v1/support/diagnostics", get(support_diagnostics))
        .route("/v1/alerts", get(list_alerts))
        .route(
            "/v1/alerts/preferences",
            axum::routing::put(update_alert_preferences),
        )
        .route(
            behavior_channel::DECISIONS_PATH,
            axum::routing::post(behavior_decision),
        )
        .route("/v1/access", get(access))
        .route(
            "/v1/access/{decision_id}/reconcile",
            axum::routing::post(reconcile_access),
        )
        .route("/v1/voice/commands", axum::routing::post(voice_command))
        .route(
            "/v1/voice/confirmations",
            axum::routing::post(voice_confirmation),
        )
        .route("/v1/voice/audit", get(voice_audit))
        .route("/v1/privacy/categories", get(privacy_categories))
        .route(
            "/v1/privacy/transcripts",
            get(export_personal_transcripts).delete(erase_personal_transcripts),
        )
        .route("/v1/privacy/erasure-audit", get(personal_erasure_audit))
        .route(
            "/v1/voice/suggestions/next",
            axum::routing::post(next_voice_suggestion),
        )
        .route(
            "/v1/voice/memory",
            get(list_voice_memory).delete(clear_voice_memory),
        )
        .route("/v1/voice/memory/export", get(list_voice_memory))
        .route(
            "/v1/voice/memory/profile",
            axum::routing::put(update_voice_profile),
        )
        .route(
            "/v1/voice/memory/{key}",
            axum::routing::put(put_voice_memory).delete(delete_voice_memory),
        )
        .route("/v1/pairings", axum::routing::post(create_pairing))
        .route("/v1/pairings/redeem", axum::routing::post(redeem_pairing))
        .route("/v1/credentials", get(list_credentials))
        .route("/v1/guest/grants", get(list_guest_grants))
        .route("/v1/guest/audit", get(guest_audit))
        .route("/v1/guest/commands", axum::routing::post(guest_command))
        .route(
            "/v1/guest/grants/{credential_id}/{device_id}",
            axum::routing::put(grant_guest_scope).delete(revoke_guest_scope),
        )
        .route(
            "/v1/backup",
            axum::routing::post(create_backup).get(list_backups),
        )
        .route("/v1/system/releases", get(list_releases))
        .route("/v1/energy", get(energy_overview))
        .route(
            "/v1/energy/tariff",
            get(energy_tariff).put(set_energy_tariff),
        )
        .route(
            "/v1/adapters/shelly/devices",
            get(shelly_devices).post(pair_shelly),
        )
        .route("/v1/adapters/shelly/discovery", get(discover_shelly))
        .route(
            "/v1/adapters/shelly/devices/{shelly_id}",
            axum::routing::delete(unpair_shelly),
        )
        .route("/v1/migration/ha/preview", get(ha_migration_preview))
        .route("/v1/migration/ha/moves", get(ha_migration_moves))
        .route(
            "/v1/migration/ha/move",
            axum::routing::post(ha_migration_move),
        )
        .route(
            "/v1/migration/ha/return",
            axum::routing::post(ha_migration_return),
        )
        .route(
            "/v1/energy/plan",
            get(energy_plan_view)
                .put(approve_energy_plan)
                .delete(stop_energy_plan),
        )
        .route(
            "/v1/energy/plan/preview",
            axum::routing::post(energy_plan_preview),
        )
        .route(
            "/v1/credentials/{credential_id}",
            axum::routing::delete(revoke_credential),
        );
    if panel_dir.is_some() {
        router = router.route("/", get(panel_home));
    }
    let router = router.with_state(state);
    if let Some(dir) = panel_dir {
        router.fallback_service(ServeDir::new(dir))
    } else {
        router
    }
}

async fn panel_home(State(state): State<AppState>, headers: HeaderMap) -> Html<String> {
    let html = state
        .panel_index
        .as_ref()
        .expect("panel index validated at startup");
    let base = headers
        .get("x-ingress-path")
        .and_then(|value| value.to_str().ok())
        .filter(|path| {
            path.starts_with('/')
                && path.len() <= 256
                && path
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"/_-".contains(&byte))
        })
        .map(|path| format!("{}/", path.trim_end_matches('/')))
        .unwrap_or_else(|| "/".to_owned());
    Html(html.replacen("<base href=\"/\">", &format!("<base href=\"{base}\">"), 1))
}

async fn ingress_guard(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    if peer.ip() != IpAddr::V4(Ipv4Addr::new(172, 30, 32, 2)) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(request).await)
}

fn with_ingress_guard(router: Router, ingress_only: bool) -> Router {
    if ingress_only {
        router.layer(middleware::from_fn(ingress_guard))
    } else {
        router
    }
}

/// Zariadenie tak, ako ho vydá API: pozorovaný stav plus miestnosť z registrov.
///
/// Miestnosť sa spája až tu. Inventár drží pozorovaný stav a mení sa s každou
/// udalosťou; miestnosti sa menia zriedka a prichádzajú z iného zdroja. Keby
/// `area_id` žilo v samotnom zariadení, každá zmena stavu by ho musela niesť so
/// sebou a presun jednej entity by znamenal prepísať celý inventár.
#[derive(Serialize)]
struct DeviceView {
    #[serde(flatten)]
    device: ha::Device,
    /// Durable grouping identity; command and stored rule IDs remain endpoint IDs.
    physical_device_id: Option<String>,
    /// Chýba, keď zariadenie v Home Assistante miestnosť nemá. Je to legitímny
    /// stav domácnosti, nie chyba.
    area_id: Option<String>,
    area_name: Option<String>,
}

fn device_views(devices: Vec<ha::Device>, rooms: &RegistrySnapshot) -> Vec<DeviceView> {
    let names: BTreeMap<&str, &str> = rooms
        .areas
        .iter()
        .map(|area| (area.area_id.as_str(), area.name.as_str()))
        .collect();
    devices
        .into_iter()
        .map(|device| {
            let area_id = rooms.area_of_device.get(&device.device_id).cloned();
            let area_name = area_id
                .as_deref()
                .and_then(|id| names.get(id))
                .map(|name| (*name).to_owned());
            DeviceView {
                device,
                physical_device_id: None,
                area_id,
                area_name,
            }
        })
        .collect()
}

async fn identified_device_views(
    state: &AppState,
    devices: Vec<ha::Device>,
    rooms: &RegistrySnapshot,
) -> Result<Vec<DeviceView>, StatusCode> {
    let ledger = state.ledger.lock().await;
    let identities = physical_identity::observe(&ledger, &state.household_id, &devices, rooms)
        .map_err(map_ledger_error)?;
    let ids: BTreeMap<_, _> = identities
        .into_iter()
        .map(|item| (item.endpoint_id, item.physical_id))
        .collect();
    let mut views = device_views(devices, rooms);
    for view in &mut views {
        view.physical_device_id = ids.get(&view.device.device_id).cloned();
    }
    Ok(views)
}

async fn devices(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<DeviceView>>, StatusCode> {
    principal(&headers, &state).await?;
    let rooms = state.ha_registry.snapshot().await;
    Ok(Json(
        identified_device_views(&state, state.inventory.devices().await, &rooms).await?,
    ))
}

/// A v1 wire `device` message. The panel's richer DeviceView remains its
/// existing API; this route deliberately emits only schema-defined fields.
#[derive(Serialize)]
struct ContractDevice {
    schema_version: &'static str,
    kind: &'static str,
    household_id: String,
    device_id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    room_id: Option<String>,
    provider: &'static str,
    provider_device_ref: String,
    availability: ha::Availability,
}

fn contract_v1_id(value: &str) -> bool {
    value.len() <= 128
        && value
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
}

fn contract_v1_text(value: &str, max_chars: usize) -> bool {
    !value.is_empty() && value.chars().count() <= max_chars
}

async fn contract_devices(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ContractDevice>>, StatusCode> {
    principal(&headers, &state).await?;
    let rooms = state.ha_registry.snapshot().await;
    let views = device_views(state.inventory.devices().await, &rooms);
    let messages = views
        .into_iter()
        .map(|view| {
            let device = &view.device;
            if !contract_v1_id(&state.household_id)
                || !contract_v1_id(&device.device_id)
                || !view.area_id.as_deref().map_or(true, contract_v1_id)
                || !contract_v1_text(&device.name, 160)
                || !contract_v1_text(device.provider, 80)
                || !contract_v1_text(&device.provider_device_ref, 256)
            {
                return None;
            }
            Some(ContractDevice {
                schema_version: "1.0",
                kind: "device",
                household_id: state.household_id.clone(),
                device_id: view.device.device_id,
                name: view.device.name,
                room_id: view.area_id,
                provider: view.device.provider,
                provider_device_ref: view.device.provider_device_ref,
                availability: view.device.availability,
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(StatusCode::BAD_GATEWAY)?;
    Ok(Json(messages))
}

#[derive(Serialize)]
struct ContractCapability {
    schema_version: &'static str,
    kind: &'static str,
    household_id: String,
    device_id: String,
    capability_id: &'static str,
    capability_type: &'static str,
    readable: bool,
    writable: bool,
    value_type: &'static str,
}

async fn contract_capabilities(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ContractCapability>>, StatusCode> {
    principal(&headers, &state).await?;
    let messages = state
        .inventory
        .devices()
        .await
        .into_iter()
        .map(|device| {
            if !contract_v1_id(&state.household_id)
                || !contract_v1_id(&device.device_id)
                || !contract_v1_id(device.capability_id)
                || !contract_v1_text(device.capability_type, 80)
            {
                return None;
            }
            Some(ContractCapability {
                schema_version: "1.0",
                kind: "capability",
                household_id: state.household_id.clone(),
                device_id: device.device_id,
                capability_id: device.capability_id,
                capability_type: device.capability_type,
                readable: true,
                writable: device.writable,
                value_type: "boolean",
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(StatusCode::BAD_GATEWAY)?;
    Ok(Json(messages))
}

#[derive(Serialize)]
struct InventoryView {
    household: HouseholdView,
    areas: Vec<AreaView>,
    devices: Vec<DeviceView>,
    home_assistant: InventorySource,
}

#[derive(Serialize)]
struct HouseholdView {
    household_id: String,
    /// Názov domácnosti z Home Assistanta. Chýba, kým sedenie nenačíta
    /// konfiguráciu, a panel si ho vtedy nesmie domyslieť.
    name: Option<String>,
}

#[derive(Serialize)]
struct AreaView {
    area_id: String,
    name: String,
    /// Zariadenia v tejto miestnosti. Prázdna miestnosť sa neskrýva — v
    /// domácnosti existuje aj vtedy, keď v nej zatiaľ nič nie je.
    device_ids: Vec<String>,
}

#[derive(Serialize)]
struct InventorySource {
    /// Stav prepojenia. Je v tejto odpovedi preto, aby sa prázdny inventár nedal
    /// prečítať ako prázdna domácnosť: bez neho „nič nevidíme" a „nič tam nie je"
    /// vyzerajú úplne rovnako.
    state: LinkState,
    /// Registre sa nepodarilo prečítať celé, takže miestnosti chýbajú aj vtedy,
    /// keď ich domácnosť má. Stáva sa to pri tokene bez administrátorských práv.
    rooms_incomplete: bool,
}

/// Domácnosť, jej miestnosti a jej zariadenia v jednej odpovedi.
///
/// V jednej preto, že miestnosti a zariadenia musia byť z toho istého okamihu.
/// Dvoma dotazmi sa dá dostať zoznam miestností a k nemu zariadenie, ktoré
/// ukazuje do miestnosti, čo medzitým zanikla.
///
/// Čítanie stačí s ktorýmkoľvek platným tokenom, rovnako ako `GET /v1/access`:
/// rola rozhoduje o ovládaní, nie o tom, či člen domácnosti vidí, čo v nej je.
/// Domácnosť je jedna na jednotku a token je na ňu naviazaný, takže iná
/// domácnosť sa do odpovede dostať nemôže.
async fn inventory(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<InventoryView>, StatusCode> {
    principal(&headers, &state).await?;
    let rooms = state.ha_registry.snapshot().await;
    let devices = identified_device_views(&state, state.inventory.devices().await, &rooms).await?;
    let areas = rooms
        .areas
        .iter()
        .map(|area| AreaView {
            area_id: area.area_id.clone(),
            name: area.name.clone(),
            device_ids: devices
                .iter()
                .filter(|view| view.area_id.as_deref() == Some(area.area_id.as_str()))
                .map(|view| view.device.device_id.clone())
                .collect(),
        })
        .collect();
    Ok(Json(InventoryView {
        household: HouseholdView {
            household_id: state.household_id.clone(),
            name: rooms.location_name.clone(),
        },
        areas,
        devices,
        home_assistant: InventorySource {
            state: state.ha_link.status().await.state,
            rooms_incomplete: rooms.partial,
        },
    }))
}

/// Only the owner may inspect people and the rules that connect them to
/// devices. A missing HA connection makes this graph incomplete, never empty.
async fn dependencies(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<dependency_graph::Graph>, StatusCode> {
    let owner = household_owner(&headers, &state).await?;
    let rooms = state.ha_registry.snapshot().await;
    let devices = state.inventory.devices().await;
    let link = state.ha_link.status().await;
    let link_state = match link.state {
        LinkState::NotConfigured => "not_configured",
        LinkState::Connecting => "connecting",
        LinkState::Connected => "connected",
        LinkState::Disconnected => "disconnected",
    };
    let ledger = state.ledger.lock().await;
    let endpoints = physical_identity::observe(&ledger, &state.household_id, &devices, &rooms)
        .map_err(map_ledger_error)?;
    let active =
        rule_trigger::active_rules(&ledger, &state.household_id).map_err(map_ledger_error)?;
    let mut plans = Vec::new();
    let mut plans_complete = true;
    for rule in active {
        if let Some(plan) =
            plan_run::approved(&ledger, &state.household_id, &rule.plan_id, rule.revision)
                .map_err(map_ledger_error)?
        {
            plans.push(plan);
        } else {
            plans_complete = false;
        }
    }
    let credentials =
        identity::credentials(&ledger, &state.household_id).map_err(map_identity_error)?;
    Ok(Json(dependency_graph::build(
        &endpoints,
        &plans,
        &credentials,
        &owner.actor_id,
        link_state,
        link.state == LinkState::Connected && !rooms.partial && plans_complete,
    )))
}

/// A proposal is based on the current live inventory and HA device registry.
/// Only the owner sees it; no merge is inferred from a matching display name.
async fn device_identity_proposals(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<physical_identity::MergeProposal>>, StatusCode> {
    household_owner(&headers, &state).await?;
    let rooms = state.ha_registry.snapshot().await;
    let devices = state.inventory.devices().await;
    let ledger = state.ledger.lock().await;
    let identities = physical_identity::observe(&ledger, &state.household_id, &devices, &rooms)
        .map_err(map_ledger_error)?;
    Ok(Json(physical_identity::proposals(&identities, &rooms)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MergeDeviceIdentity {
    keep_endpoint_id: String,
    join_endpoint_id: String,
}

async fn merge_device_identity(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<MergeDeviceIdentity>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    household_owner(&headers, &state).await?;
    if input.keep_endpoint_id == input.join_endpoint_id
        || !valid_opaque_id(&input.keep_endpoint_id)
        || !valid_opaque_id(&input.join_endpoint_id)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let rooms = state.ha_registry.snapshot().await;
    let devices = state.inventory.devices().await;
    let ledger = state.ledger.lock().await;
    let identities = physical_identity::observe(&ledger, &state.household_id, &devices, &rooms)
        .map_err(map_ledger_error)?;
    let proposals = physical_identity::proposals(&identities, &rooms);
    if !physical_identity::confirm(
        &ledger,
        &state.household_id,
        &proposals,
        &input.keep_endpoint_id,
        &input.join_endpoint_id,
    )
    .map_err(map_ledger_error)?
    {
        return Err(StatusCode::CONFLICT);
    }
    Ok(Json(
        serde_json::json!({"merged": true, "endpoints_preserved": true}),
    ))
}

#[derive(Serialize)]
struct Principal {
    household_id: String,
    actor_id: String,
    role: Role,
    can_control_devices: bool,
    /// Vyplnené pri vydanej kreditíve. Tokeny z konfigurácie kreditívu nemajú,
    /// pretože ich nikto nevydal — sú bootstrapom tejto jednotky.
    credential_id: Option<String>,
}

/// Kto požiadavku poslal.
///
/// Najprv sa skúšajú tokeny z konfigurácie; sú bootstrapom pilota a nesiahajú do
/// databázy. Až potom sa hľadá vydaná kreditíva, a to podľa odtlačku, nie podľa
/// tajomstva.
async fn principal(headers: &HeaderMap, state: &AppState) -> Result<Principal, StatusCode> {
    let tokens = [
        (state.write_token.as_deref(), Role::Owner, "pilot-owner"),
        (state.member_token.as_deref(), Role::Member, "pilot-member"),
        (state.guest_token.as_deref(), Role::Guest, "pilot-guest"),
        (state.read_token.as_deref(), Role::Service, "pilot-service"),
    ];
    // Jednotka bez jediného nastaveného tokenu nie je nakonfigurovaná, nie
    // neoprávnená; bez hlavičky sa to inak nedá rozlíšiť.
    let configured = tokens.iter().any(|(token, _, _)| token.is_some());
    let supplied = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.as_bytes().strip_prefix(b"Bearer "))
        .ok_or(if configured {
            StatusCode::UNAUTHORIZED
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        })?;
    for (token, role, actor_id) in tokens {
        if token.is_some_and(|value| supplied.ct_eq(value.as_bytes()).unwrap_u8() == 1) {
            return Ok(Principal {
                household_id: state.household_id.clone(),
                actor_id: actor_id.to_owned(),
                role,
                can_control_devices: role.can_control_devices(),
                credential_id: None,
            });
        }
    }
    // Zámok sa drží iba na dobu overenia a pustí sa pred návratom, aby ho mohla
    // obsluha požiadavky vzápätí vziať znova.
    let identity = {
        let mut ledger = state.ledger.lock().await;
        identity::authenticate(&mut ledger, &state.household_id, supplied, Utc::now()).map_err(
            |error| {
                tracing::error!(%error, "checking the presented credential failed");
                StatusCode::INTERNAL_SERVER_ERROR
            },
        )?
    };
    match identity {
        Some(identity) => Ok(Principal {
            household_id: identity.household_id,
            actor_id: identity.actor_id,
            role: identity.role,
            can_control_devices: identity.role.can_control_devices(),
            credential_id: Some(identity.credential_id),
        }),
        // Predložené tajomstvo nepatrí ani konfigurácii, ani žiadnej platnej
        // kreditíve. Na nenakonfigurovanej jednotke to nie je otázka oprávnenia.
        None if !configured => Err(StatusCode::SERVICE_UNAVAILABLE),
        None => Err(StatusCode::UNAUTHORIZED),
    }
}

async fn me(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Principal>, StatusCode> {
    Ok(Json(principal(&headers, &state).await?))
}

/// Posledný potvrdený stav a otvorené incidenty časovo obmedzených grantov.
///
/// Prehľad je iba na čítanie, takže stačí ktorýkoľvek platný token; zosúladenie
/// beží v plánovači, nie z tejto požiadavky.
async fn access(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<AccessState>>, StatusCode> {
    principal(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    grant::overview(&ledger, &state.household_id)
        .map(Json)
        .map_err(|error| {
            tracing::error!(%error, "reading the timed access overview failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// Identifikátor rozhodnutia je v kontrakte UUID; dlhší vstup netreba ani čítať.
const MAX_DECISION_ID: usize = 64;

/// Čo vyžiadané zosúladenie urobilo, aj s tým, čo o grante vieme potom.
#[derive(Serialize)]
struct ReconcileReceipt {
    outcome: ha_command::ReconcileOutcome,
    /// Stav grantu po prechode. Panel ho prekreslí z tohto, nie z domnienky o
    /// tom, čo stlačenie spôsobilo.
    access: AccessState,
}

/// Vyžiada jeden prechod zosúladenia nad jedným grantom.
///
/// Toto je tlačidlo pre človeka, ktorý vidí otvorený incident a nechce čakať na
/// ďalší periodický prechod. Zámerne nerobí nič, čo by periodický prechod
/// neurobil sám: posiela výlučne uzatváraciu hodnotu, nekrátí platné okno a
/// nepreskakuje limit pokusov. Nedá sa ním teda nič otvoriť a nie je to ani
/// náhrada za odobranie prístupu.
///
/// Smie to iba vlastník. Nie preto, že by to bolo nebezpečné, ale preto, že je
/// to zásah do fyzického sveta domácnosti a audit má povedať kto.
async fn reconcile_access(
    State(state): State<AppState>,
    Path(decision_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<ReconcileReceipt>, StatusCode> {
    household_owner(&headers, &state).await?;
    if decision_id.len() > MAX_DECISION_ID {
        return Err(StatusCode::NOT_FOUND);
    }
    let ha_config = state
        .ha_config
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let mut ledger = state.ledger.lock().await;
    let outcome = ha_command::reconcile_grant(
        ha_config,
        &state.inventory,
        &mut ledger,
        &decision_id,
        Utc::now(),
    )
    .await
    .map_err(|error| {
        tracing::error!(%error, "the requested reconciliation failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?
    .ok_or(StatusCode::NOT_FOUND)?;
    let access = grant::access_state(&ledger, &decision_id)
        .map_err(|error| {
            tracing::error!(%error, "reading the grant after reconciliation failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?;
    tracing::info!(
        decision_id = %decision_id,
        outcome = ?outcome,
        state = ?access.grant.state,
        "reconciliation requested by the owner"
    );
    Ok(Json(ReconcileReceipt { outcome, access }))
}

async fn create_command(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<NewCommand>,
) -> Result<Json<Snapshot>, StatusCode> {
    let caller = authorized_controller(&headers, &state, &input.household_id)
        .await
        .map_err(|refusal| refusal.status)?;
    // Bez HA ide povel iba na zariadenie lokálneho adaptéra (ELYSIUM-476).
    // Ostatné ostávajú 503 ako doteraz: jednotka bez HA ich nemá ako poslať.
    if state.ha_config.is_none() && !input.device_id.starts_with(shelly::DEVICE_PREFIX) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let mut ledger = state.ledger.lock().await;
    let snapshot = ha_command::run_power_command(
        state.ha_config.as_ref(),
        &state.inventory,
        &mut ledger,
        CommandRequest {
            household_id: input.household_id,
            command_id: format!("cmd:{}", Uuid::new_v4()),
            device_id: input.device_id,
            capability_id: "power".to_owned(),
            value: Value::Bool(input.value),
            actor: caller,
            idempotency_key: input.idempotency_key,
            correlation_id: input.correlation_id,
        },
    )
    .await
    .map_err(map_execution_error)?;
    Ok(Json(snapshot))
}

fn map_plan_rejection(rejection: Rejection) -> StatusCode {
    match rejection {
        Rejection::ForeignHousehold | Rejection::Actor | Rejection::Role => StatusCode::FORBIDDEN,
        Rejection::StaleState => StatusCode::CONFLICT,
        _ => StatusCode::UNPROCESSABLE_ENTITY,
    }
}

/// A manual run has an independent caller-supplied run ID. Its reservation is
/// durable before the first command, and a repeated ID only returns that run.
async fn run_manual_plan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<NewPlanRun>,
) -> Result<Json<plan_run::RunReceipt>, StatusCode> {
    let caller = principal(&headers, &state).await?;
    if !caller.can_control_devices || input.plan.household_id != state.household_id {
        return Err(StatusCode::FORBIDDEN);
    }
    let actor = Actor {
        actor_type: ActorType::User,
        actor_id: caller.actor_id,
    };
    let ledger = state.ledger.lock().await;
    if plan_run::get(&ledger, &state.household_id, &input.run_id)
        .map_err(map_ledger_error)?
        .is_some()
    {
        let (receipt, _) =
            plan_run::start(&ledger, &input.run_id, &input.plan).map_err(map_ledger_error)?;
        return Ok(Json(receipt));
    }
    let devices = state.inventory.devices().await;
    let rooms = state.ha_registry.snapshot().await;
    physical_identity::observe(&ledger, &state.household_id, &devices, &rooms)
        .map_err(map_ledger_error)?;
    let validation_devices =
        physical_identity::with_physical_aliases(&ledger, &state.household_id, &devices)
            .map_err(map_ledger_error)?;
    // A sensitive device or a step marked `requires_confirmation` runs only
    // with a confirmation from the preview of this exact plan (ELYSIUM-458).
    let needs_confirmation = touches_sensitive(&state, &input.plan, &validation_devices)
        || input
            .plan
            .steps
            .iter()
            .any(|step| step.requires_confirmation);
    let validated = if needs_confirmation {
        rule_plan::validate_confirmed
    } else {
        rule_plan::validate
    };
    let order = validated(
        &input.plan,
        &state.household_id,
        &actor,
        caller.role,
        &validation_devices,
    )
    .map_err(map_plan_rejection)?;
    if needs_confirmation && input.confirmation_id.is_none() {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let ha_config = state.ha_config.as_ref();
    if needs_confirmation {
        let digest = plan_preview::digest(&input.plan).map_err(map_ledger_error)?;
        let confirmed = plan_preview::consume_confirmation(
            &ledger,
            &state.household_id,
            &actor.actor_id,
            input.confirmation_id.as_deref().unwrap_or_default(),
            &digest,
            Utc::now(),
        )
        .map_err(map_ledger_error)?;
        // Expired, used, someone else's or for another version of the plan.
        if !confirmed {
            return Err(StatusCode::CONFLICT);
        }
    }
    let (_, created) =
        plan_run::start(&ledger, &input.run_id, &input.plan).map_err(map_ledger_error)?;
    if !created {
        return plan_run::get(&ledger, &state.household_id, &input.run_id)
            .map_err(map_ledger_error)?
            .map(Json)
            .ok_or(StatusCode::NOT_FOUND);
    }
    drop(ledger);
    execute_plan(
        &state,
        ha_config,
        &input.run_id,
        &input.plan,
        &order,
        &actor,
    )
    .await
    .map(Json)
    .map_err(map_ledger_error)
}

/// A trigger never runs a plan with a sensitive device; a person runs one
/// only with a confirmation from the preview.
fn touches_sensitive(state: &AppState, plan: &Plan, devices: &[ha::Device]) -> bool {
    plan.steps
        .iter()
        .any(|step| step_sensitive(state, step, devices))
}

fn step_sensitive(state: &AppState, step: &rule_plan::Step, devices: &[ha::Device]) -> bool {
    device_sensitive(state, &step.device_id, devices)
}

fn device_sensitive(state: &AppState, device_id: &str, devices: &[ha::Device]) -> bool {
    state.sensitive_devices.iter().any(|id| id == device_id)
        || devices.iter().any(|device| {
            device.device_id == device_id
                && state
                    .sensitive_devices
                    .contains(&format!("ha:{}", device.provider_device_ref))
        })
}

/// What a manual plan would do, before anything is sent (ELYSIUM-458): steps
/// in run order with current and target state, permissions, warnings and the
/// expected outcome. A plan that needs confirmation gets a one-time
/// confirmation for this caller and this exact plan.
async fn preview_plan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<PlanPreviewInput>,
) -> Result<Json<plan_preview::Preview>, StatusCode> {
    let caller = principal(&headers, &state).await?;
    if !caller.can_control_devices || input.plan.household_id != state.household_id {
        return Err(StatusCode::FORBIDDEN);
    }
    let actor = Actor {
        actor_type: ActorType::User,
        actor_id: caller.actor_id.clone(),
    };
    let devices = state.inventory.devices().await;
    let rooms = state.ha_registry.snapshot().await;
    let ledger = state.ledger.lock().await;
    physical_identity::observe(&ledger, &state.household_id, &devices, &rooms)
        .map_err(map_ledger_error)?;
    let validation_devices =
        physical_identity::with_physical_aliases(&ledger, &state.household_id, &devices)
            .map_err(map_ledger_error)?;
    let validation = rule_plan::validate_confirmed(
        &input.plan,
        &state.household_id,
        &actor,
        caller.role,
        &validation_devices,
    );
    let now = Utc::now();
    let mut contexts = Vec::with_capacity(input.plan.steps.len());
    for step in &input.plan.steps {
        let device =
            physical_identity::resolve(&ledger, &state.household_id, &step.device_id, &devices)
                .map_err(map_ledger_error)?;
        let mut ids = vec![step.device_id.clone()];
        if let Some(device) = device.as_ref().filter(|d| d.device_id != step.device_id) {
            ids.push(device.device_id.clone());
        }
        contexts.push(plan_preview::StepContext {
            sensitive: step_sensitive(&state, step, &validation_devices),
            open_grant: plan_preview::open_grant(&ledger, &state.household_id, &ids)
                .map_err(map_ledger_error)?,
            open_incidents: plan_preview::open_incidents(&ledger, &state.household_id, &ids)
                .map_err(map_ledger_error)?,
            later_rules: match step.value.as_bool() {
                Some(value) => {
                    plan_preview::later_rules(&ledger, &state.household_id, &ids, value, now)
                        .map_err(map_ledger_error)?
                }
                None => Vec::new(),
            },
            device,
        });
    }
    let mut preview = plan_preview::build(&input.plan, caller.role, validation, &contexts)
        .map_err(map_ledger_error)?;
    if preview.verdict == "needs_confirmation" {
        preview.confirmation = Some(
            plan_preview::issue_confirmation(
                &ledger,
                &state.household_id,
                &caller.actor_id,
                &preview.plan_digest,
                now,
            )
            .map_err(map_ledger_error)?,
        );
    }
    Ok(Json(preview))
}

/// Pause before sending a command again that provably never left Genesis.
const PLAN_RETRY_BACKOFF: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_millis(750)
};

/// Runs a reserved plan in dependency order (ELYSIUM-503).
///
/// Each step holds the ledger lock for its command, as every other command
/// path does, so no Genesis command interleaves with it. The lock is released
/// between retries. A step that is not device-confirmed stops the run; with
/// `on_failure: compensate`, the earlier confirmed steps are undone in reverse
/// order, each only when `plan_exec::compensation` proves it safe.
async fn execute_plan(
    state: &AppState,
    ha_config: Option<&HaConfig>,
    run_id: &str,
    plan: &Plan,
    order: &[usize],
    actor: &Actor,
) -> Result<plan_run::RunReceipt, LedgerError> {
    let result = execute_steps(state, ha_config, run_id, plan, order, actor).await;
    if let Err(error) = &result {
        // A run must not stay `running` until the next restart: what was sent
        // is not known, so it ends `unknown` with an incident right away.
        tracing::error!(%error, run_id, "plan run aborted by a ledger error");
        let ledger = state.ledger.lock().await;
        let _ = plan_run::open_incident(&ledger, &state.household_id, run_id, "executor_error");
        let _ = plan_run::finish(&ledger, run_id, "unknown");
    }
    result
}

async fn execute_steps(
    state: &AppState,
    ha_config: Option<&HaConfig>,
    run_id: &str,
    plan: &Plan,
    order: &[usize],
    actor: &Actor,
) -> Result<plan_run::RunReceipt, LedgerError> {
    // The state before a step is read only when some step may ask to undo it.
    let may_compensate = plan
        .steps
        .iter()
        .any(|step| step.on_failure == FailurePolicy::Compensate);
    let mut confirmed: Vec<(usize, Option<bool>)> = Vec::new();
    for &index in order {
        let step = &plan.steps[index];
        let desired = step
            .value
            .as_bool()
            .ok_or(LedgerError::Invalid("plan step value"))?;
        let mut prior = None;
        let mut attempt = 0;
        let status = loop {
            let command_id = format!("cmd:{}", Uuid::new_v4());
            let (status, retry) = {
                let mut ledger = state.ledger.lock().await;
                if attempt == 0 {
                    plan_run::reserve_step(&ledger, run_id, &step.step_id, &command_id)?;
                    if may_compensate {
                        prior = read_power(state, ha_config, &mut ledger, &step.device_id)
                            .await?
                            .and_then(|readback| readback.power);
                    }
                } else {
                    plan_run::retry_step(&ledger, run_id, &step.step_id, &command_id)?;
                }
                let outcome = send_plan_command(
                    state,
                    ha_config,
                    &mut ledger,
                    PlanCommand {
                        run_id,
                        command_id,
                        device_id: &step.device_id,
                        capability_id: &step.capability_id,
                        value: desired,
                        actor,
                        purpose: "step",
                    },
                )
                .await?;
                plan_run::settle_step(&ledger, run_id, &step.step_id, outcome.0.clone())?;
                if attempt > 0 {
                    plan_run::settle_action(&ledger, run_id, &step.step_id, outcome.0.clone())?;
                }
                outcome
            };
            if retry && attempt < plan_exec::RETRY_LIMIT {
                attempt += 1;
                tokio::time::sleep(PLAN_RETRY_BACKOFF * attempt).await;
                continue;
            }
            break status;
        };
        if status == Status::DeviceConfirmed {
            confirmed.push((index, prior));
            continue;
        }
        tracing::warn!(run_id, step_id = %step.step_id, ?status, "plan step not confirmed; the run stops");
        let mut problem = (status != Status::Failed).then(|| "step_result_unverified".to_owned());
        let compensate = step.on_failure == FailurePolicy::Compensate && !confirmed.is_empty();
        if compensate {
            for &(done, prior) in confirmed.iter().rev() {
                if let Err(reason) =
                    compensate_step(state, ha_config, run_id, &plan.steps[done], prior, actor)
                        .await?
                {
                    problem.get_or_insert(reason);
                }
            }
        }
        let ledger = state.ledger.lock().await;
        let run_state = match (&problem, compensate) {
            (Some(reason), _) => {
                plan_run::open_incident(&ledger, &state.household_id, run_id, reason)?;
                "unknown"
            }
            (None, true) => "compensated",
            (None, false) => "failed",
        };
        return plan_run::finish(&ledger, run_id, run_state);
    }
    let ledger = state.ledger.lock().await;
    plan_run::finish(&ledger, run_id, "completed")
}

struct PlanCommand<'a> {
    run_id: &'a str,
    command_id: String,
    device_id: &'a str,
    capability_id: &'a str,
    value: bool,
    actor: &'a Actor,
    purpose: &'static str,
}

/// Sends one plan command under the caller's ledger lock. Returns its status
/// and whether it provably never left Genesis, so a new command may follow.
async fn send_plan_command(
    state: &AppState,
    ha_config: Option<&HaConfig>,
    ledger: &mut Ledger,
    command: PlanCommand<'_>,
) -> Result<(Status, bool), LedgerError> {
    let request = CommandRequest {
        household_id: state.household_id.clone(),
        command_id: command.command_id,
        device_id: command.device_id.to_owned(),
        capability_id: command.capability_id.to_owned(),
        value: Value::Bool(command.value),
        actor: command.actor.clone(),
        idempotency_key: format!("plan:{}:{}", command.purpose, Uuid::new_v4()),
        correlation_id: command.run_id.to_owned(),
    };
    match ha_command::run_power_command(ha_config, &state.inventory, ledger, request).await {
        Ok(snapshot) => {
            let retry = plan_exec::retry_safe(&snapshot);
            Ok((snapshot.status, retry))
        }
        // Refused before the ledger accepted anything: nothing was sent.
        Err(ExecutionError::UnknownDevice | ExecutionError::NotExecutable) => {
            Ok((Status::Failed, true))
        }
        Err(error) => {
            tracing::warn!(%error, run_id = command.run_id, "plan command outcome cannot be proven");
            Ok((Status::Unknown, false))
        }
    }
}

/// Reads the device's state from HA right now. `None` when the device or HA
/// cannot be reached.
async fn read_power(
    state: &AppState,
    ha_config: Option<&HaConfig>,
    // `&mut`, not `&`: a shared ledger reference held across an await would
    // make the future `!Send`.
    ledger: &mut Ledger,
    device_id: &str,
) -> Result<Option<plan_exec::Readback>, LedgerError> {
    let live = state.inventory.devices().await;
    let Some(device) = physical_identity::resolve(ledger, &state.household_id, device_id, &live)?
    else {
        return Ok(None);
    };
    // Shelly has no HA context ID. A cached inventory value cannot prove a
    // safe compensation, so leave the prior state unknown for that route.
    let Some(ha_config) = ha_config.filter(|_| device.provider == "home_assistant") else {
        return Ok(None);
    };
    Ok(ha_command::read_back(ha_config, &device.provider_device_ref).await)
}

/// Undoes one confirmed step if `plan_exec::compensation` proves it safe.
/// `Ok(Err(reason))` means the step's change stays without proof that undoing
/// it would be right; the run then ends `unknown` with an incident.
async fn compensate_step(
    state: &AppState,
    ha_config: Option<&HaConfig>,
    run_id: &str,
    step: &rule_plan::Step,
    prior: Option<bool>,
    actor: &Actor,
) -> Result<Result<(), String>, LedgerError> {
    let value = step
        .value
        .as_bool()
        .ok_or(LedgerError::Invalid("plan step value"))?;
    // One lock from the check to the undo: no Genesis command can slip between.
    let mut ledger = state.ledger.lock().await;
    let command_id =
        plan_run::step_command(&ledger, run_id, &step.step_id)?.ok_or(LedgerError::NotFound)?;
    let confirmed_context = ledger
        .get(&command_id)?
        .and_then(|snapshot| snapshot.evidence)
        .map(|evidence| evidence.reference);
    let live = state.inventory.devices().await;
    let target_device =
        physical_identity::resolve(&ledger, &state.household_id, &step.device_id, &live)?;
    let target = target_device
        .as_ref()
        .map(|device| device.provider_device_ref.clone());
    let mut newer_command = false;
    for later in plan_run::later_commands(&ledger, &state.household_id, &command_id)? {
        let other = physical_identity::resolve(
            &ledger,
            &state.household_id,
            &later.request.device_id,
            &live,
        )?
        .map(|device| device.provider_device_ref);
        // An unresolvable target might be this device under another name.
        if other.is_none() || other == target {
            newer_command = true;
            break;
        }
    }
    let readback = match (target_device.as_ref(), ha_config) {
        (Some(device), Some(ha_config)) if device.provider == "home_assistant" => {
            ha_command::read_back(ha_config, &device.provider_device_ref).await
        }
        _ => None,
    };
    let decision = plan_exec::compensation(
        &plan_exec::CompletedStep {
            value,
            prior,
            confirmed_context: confirmed_context.as_deref(),
            newer_command,
        },
        readback.as_ref(),
    );
    match decision {
        plan_exec::Compensation::NotNeeded => {
            plan_run::record_action(
                &ledger,
                run_id,
                &step.step_id,
                "compensation_skipped",
                None,
                "not_needed",
                Some("prior_state_equal"),
            )?;
            Ok(Ok(()))
        }
        plan_exec::Compensation::Unsafe(reason) => {
            plan_run::record_action(
                &ledger,
                run_id,
                &step.step_id,
                "compensation_skipped",
                None,
                "unsafe",
                Some(reason),
            )?;
            Ok(Err(format!("compensation_unsafe:{reason}")))
        }
        plan_exec::Compensation::Undo(restore) => {
            let undo_id = format!("cmd:{}", Uuid::new_v4());
            plan_run::record_action(
                &ledger,
                run_id,
                &step.step_id,
                "compensation",
                Some(&undo_id),
                "reserved",
                Some(if restore { "restore:on" } else { "restore:off" }),
            )?;
            let (status, _) = send_plan_command(
                state,
                ha_config,
                &mut ledger,
                PlanCommand {
                    run_id,
                    command_id: undo_id,
                    device_id: &step.device_id,
                    capability_id: &step.capability_id,
                    value: restore,
                    actor,
                    purpose: "compensation",
                },
            )
            .await?;
            plan_run::settle_action(&ledger, run_id, &step.step_id, status.clone())?;
            Ok(match status {
                Status::DeviceConfirmed => Ok(()),
                Status::Failed => Err("compensation_failed".to_owned()),
                _ => Err("compensation_unverified".to_owned()),
            })
        }
    }
}

/// The owner approves one exact revision of a plan with a time or
/// device-state trigger (ELYSIUM-503). A fire runs that stored revision, never
/// a newer edit; approving a newer revision replaces the active trigger, and
/// an approved revision cannot change afterwards.
async fn approve_plan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(plan): Json<Plan>,
) -> Result<StatusCode, StatusCode> {
    let caller = household_owner(&headers, &state).await?;
    let devices = state.inventory.devices().await;
    let rooms = state.ha_registry.snapshot().await;
    let ledger = state.ledger.lock().await;
    approve_triggered_plan(&state, &ledger, &plan, &caller.actor_id, &devices, &rooms)?;
    Ok(StatusCode::CREATED)
}

/// Schváli plán so spúšťačom a zaregistruje spúšťač. Rovnaká cesta pre
/// ručné schválenie (ELYSIUM-503) aj presun automatizácie z HA (ELYSIUM-481).
fn approve_triggered_plan(
    state: &AppState,
    ledger: &Ledger,
    plan: &Plan,
    approved_by: &str,
    devices: &[ha::Device],
    rooms: &RegistrySnapshot,
) -> Result<(), StatusCode> {
    let actor = Actor {
        actor_type: ActorType::User,
        actor_id: approved_by.to_owned(),
    };
    let trigger = match &plan.trigger {
        rule_plan::Trigger::At { at } => Trigger::At { at: at.clone() },
        rule_plan::Trigger::DeviceState {
            device_id,
            capability_id,
            value,
        } => Trigger::DeviceState {
            device_id: device_id.clone(),
            capability_id: capability_id.clone(),
            value: value.as_bool().ok_or(StatusCode::UNPROCESSABLE_ENTITY)?,
        },
        rule_plan::Trigger::Manual => return Err(StatusCode::UNPROCESSABLE_ENTITY),
    };
    physical_identity::observe(ledger, &state.household_id, devices, rooms)
        .map_err(map_ledger_error)?;
    let validation_devices =
        physical_identity::with_physical_aliases(ledger, &state.household_id, devices)
            .map_err(map_ledger_error)?;
    rule_plan::validate_for_approval(
        plan,
        &state.household_id,
        &actor,
        Role::Owner,
        &validation_devices,
    )
    .map_err(map_plan_rejection)?;
    if touches_sensitive(state, plan, &validation_devices) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    if let Trigger::DeviceState {
        device_id,
        capability_id,
        ..
    } = &trigger
    {
        let known = validation_devices.iter().any(|device| {
            device.device_id == device_id.as_str() && device.capability_id == capability_id.as_str()
        });
        if !known {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
    }
    plan_run::approve(ledger, plan, approved_by).map_err(map_ledger_error)?;
    rule_trigger::register(
        ledger,
        &RuleTrigger {
            household_id: plan.household_id.clone(),
            plan_id: plan.plan_id.clone(),
            revision: plan.revision,
            trigger,
        },
    )
    .map_err(map_ledger_error)?;
    Ok(())
}

/// The owner checked the devices of an uncertain run. The run stays
/// `unknown`; only the alert goes away.
async fn resolve_plan_incident(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(incident_id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    household_owner(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    if plan_run::resolve_incident(&ledger, &state.household_id, &incident_id)
        .map_err(map_ledger_error)?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

async fn get_plan_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Result<Json<plan_run::RunReceipt>, StatusCode> {
    let caller = principal(&headers, &state).await?;
    if !caller.can_control_devices {
        return Err(StatusCode::FORBIDDEN);
    }
    let ledger = state.ledger.lock().await;
    plan_run::get(&ledger, &state.household_id, &run_id)
        .map_err(map_ledger_error)?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// Maximálna dĺžka prepisu. Hlasový povel je krátky; dlhší text je chyba
/// klienta, nie povel.
const MAX_TRANSCRIPT: usize = 200;

/// Identifikátor potvrdenia je UUID; dlhší vstup netreba ani čítať.
const MAX_CONFIRMATION_ID: usize = 64;

/// Kód aj token majú 64 hexadecimálnych znakov; dlhší vstup netreba čítať.
const MAX_SECRET: usize = 128;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPairing {
    household_id: String,
    role: Role,
    /// Koho bude vydaná kreditíva predstavovať. Vďaka tomu audit vie povedať
    /// kto, nie iba akou rolou.
    actor_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RedeemPairing {
    household_id: String,
    code: String,
}

/// Spustí párovanie a vráti jednorazový kód.
///
/// Kód je v odpovedi práve raz. Do logu nepatrí a v databáze je iba jeho
/// odtlačok, takže ho Genesis už nikdy nevie zopakovať — kto ho stratí, spraví
/// nové párovanie.
async fn create_pairing(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<NewPairing>,
) -> Result<(StatusCode, Json<identity::StartedPairing>), StatusCode> {
    let owner = household_owner(&headers, &state).await?;
    if input.household_id != state.household_id {
        return Err(StatusCode::FORBIDDEN);
    }
    if !valid_opaque_id(&input.actor_id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut ledger = state.ledger.lock().await;
    let pairing = identity::start_pairing(
        &mut ledger,
        &state.household_id,
        input.role,
        &input.actor_id,
        &owner.actor_id,
        Utc::now(),
    )
    .map_err(map_identity_error)?;
    tracing::info!(
        pairing_id = %pairing.pairing_id,
        role = pairing.role.as_str(),
        actor_id = %pairing.actor_id,
        "pairing started"
    );
    Ok((StatusCode::CREATED, Json(pairing)))
}

/// Vymení jednorazový kód za prístupový token.
///
/// Nepotrebuje token, pretože kód sám je oprávnenie. Nepoužiteľný kód vracia 422
/// bez toho, aby prezradil, čo mu chýba: či neexistuje, uplynul, bol použitý
/// alebo patrí inej domácnosti.
async fn redeem_pairing(
    State(state): State<AppState>,
    Json(input): Json<RedeemPairing>,
) -> Result<Json<identity::IssuedCredential>, StatusCode> {
    if input.code.is_empty() || input.code.len() > MAX_SECRET {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut ledger = state.ledger.lock().await;
    let issued = identity::redeem(&mut ledger, &input.household_id, &input.code, Utc::now())
        .map_err(map_identity_error)?
        .filter(|issued| issued.household_id == state.household_id)
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    tracing::info!(
        credential_id = %issued.credential_id,
        role = issued.role.as_str(),
        actor_id = %issued.actor_id,
        "credential issued"
    );
    Ok(Json(issued))
}

/// Vydané kreditívy domácnosti. Token medzi nimi nie je, pretože ho Genesis
/// nemá — v databáze je iba odtlačok.
async fn list_credentials(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<identity::CredentialView>>, StatusCode> {
    household_owner(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    identity::credentials(&ledger, &state.household_id)
        .map(Json)
        .map_err(map_identity_error)
}

/// Odoberie prístup. Ďalšia požiadavka s tým tokenom je 401.
async fn revoke_credential(
    State(state): State<AppState>,
    Path(credential_id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    let owner = household_owner(&headers, &state).await?;
    if credential_id.is_empty() || credential_id.len() > MAX_SECRET {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut ledger = state.ledger.lock().await;
    let revoked = identity::revoke(
        &mut ledger,
        &state.household_id,
        &credential_id,
        &owner.actor_id,
        Utc::now(),
    )
    .map_err(map_identity_error)?;
    if !revoked {
        return Err(StatusCode::NOT_FOUND);
    }
    tracing::info!(credential_id = %credential_id, "credential revoked");
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewGuestScope {
    capability_id: String,
    expires_at: String,
}

async fn grant_guest_scope(
    State(state): State<AppState>,
    Path((credential_id, device_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(input): Json<NewGuestScope>,
) -> Result<StatusCode, StatusCode> {
    let owner = household_owner(&headers, &state).await?;
    if input.capability_id != "power"
        || !valid_opaque_id(&device_id)
        || !valid_opaque_id(&credential_id)
        || !input.expires_at.ends_with('Z')
        || state.sensitive_devices.contains(&device_id)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let expires_at = DateTime::parse_from_rfc3339(&input.expires_at)
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .with_timezone(&Utc);
    let known = state.inventory.devices().await.into_iter().any(|device| {
        device.device_id == device_id && device.capability_id == "power" && device.writable
    });
    if !known {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let ledger = state.ledger.lock().await;
    let created = guest_grant::grant(
        &ledger,
        &state.household_id,
        &credential_id,
        &device_id,
        expires_at,
        &owner.actor_id,
        Utc::now(),
    )
    .map_err(map_ledger_error)?;
    if !created {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn revoke_guest_scope(
    State(state): State<AppState>,
    Path((credential_id, device_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    household_owner(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    if !guest_grant::revoke(
        &ledger,
        &state.household_id,
        &credential_id,
        &device_id,
        Utc::now(),
    )
    .map_err(map_ledger_error)?
    {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn list_guest_grants(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<guest_grant::GrantView>>, StatusCode> {
    household_owner(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    guest_grant::list(&ledger, &state.household_id)
        .map(Json)
        .map_err(map_ledger_error)
}

async fn guest_audit(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<guest_grant::AuditEvent>>, StatusCode> {
    household_owner(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    guest_grant::audit_trail(&ledger, &state.household_id)
        .map(Json)
        .map_err(map_ledger_error)
}

async fn guest_command(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<NewCommand>,
) -> Result<Json<Snapshot>, StatusCode> {
    let caller = principal(&headers, &state).await?;
    if caller.role != Role::Guest || input.household_id != state.household_id {
        return Err(StatusCode::FORBIDDEN);
    }
    if !valid_opaque_id(&input.device_id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let credential_id = caller.credential_id.ok_or(StatusCode::FORBIDDEN)?;
    if !state
        .inventory
        .devices()
        .await
        .iter()
        .any(|device| device.device_id == input.device_id)
    {
        return Err(StatusCode::NOT_FOUND);
    }
    let now = Utc::now();
    let mut ledger = state.ledger.lock().await;
    match guest_grant::allowed(
        &ledger,
        &state.household_id,
        &credential_id,
        &input.device_id,
        now,
    )
    .map_err(map_ledger_error)?
    {
        Ok(()) => {}
        Err(reason) => {
            guest_grant::audit(
                &ledger,
                &state.household_id,
                &credential_id,
                &input.device_id,
                reason.as_str(),
                now,
            )
            .map_err(map_ledger_error)?;
            return Err(StatusCode::FORBIDDEN);
        }
    }
    if state.sensitive_devices.contains(&input.device_id) {
        guest_grant::audit(
            &ledger,
            &state.household_id,
            &credential_id,
            &input.device_id,
            "sensitive_device",
            now,
        )
        .map_err(map_ledger_error)?;
        return Err(StatusCode::FORBIDDEN);
    }
    let ha_config = state
        .ha_config
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let snapshot = ha_command::run_power_command(
        Some(ha_config),
        &state.inventory,
        &mut ledger,
        CommandRequest {
            household_id: input.household_id,
            command_id: format!("cmd:{}", Uuid::new_v4()),
            device_id: input.device_id.clone(),
            capability_id: "power".into(),
            value: Value::Bool(input.value),
            actor: Actor {
                actor_type: ActorType::User,
                actor_id: caller.actor_id,
            },
            idempotency_key: input.idempotency_key,
            correlation_id: input.correlation_id,
        },
    )
    .await
    .map_err(map_execution_error)?;
    guest_grant::audit(
        &ledger,
        &state.household_id,
        &credential_id,
        &input.device_id,
        "command_submitted",
        now,
    )
    .map_err(map_ledger_error)?;
    Ok(Json(snapshot))
}

/// Vypíše konzistentnú zálohu databázy.
///
/// Zálohu robí SQLite `VACUUM INTO`, takže je celá a platná aj keď sa práve
/// zapisuje — na rozdiel od `cp` cez otvorený súbor. Obnova sem nepatrí: služba
/// nedokáže bezpečne podsunúť súbor sama sebe. Postup je v `core/README.md`.
async fn create_backup(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<backup::Backup>), StatusCode> {
    household_owner(&headers, &state).await?;
    let directory = state
        .backup_dir
        .as_deref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let ledger = state.ledger.lock().await;
    let written = backup::write(&ledger, directory, Utc::now()).map_err(|error| {
        tracing::error!(%error, "writing the backup failed");
        match error {
            backup::BackupError::AlreadyExists => StatusCode::CONFLICT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    })?;
    tracing::info!(path = %written.path, bytes = written.bytes, "backup written");
    Ok((StatusCode::CREATED, Json(written)))
}

/// Zálohy, ktoré jednotka má, najnovšia prvá.
///
/// Vidí to iba vlastník, rovnako ako vytvorenie zálohy: odpoveď nesie cesty v
/// súborovom systéme jednotky. Tajomstvo v nich nie je — meno je iba čas vzniku
/// — ale komu patrí záloha, patrí aj jej zoznam.
///
/// Prázdny zoznam znamená, že záloha ešte nebola. Nenastavený priečinok je 503,
/// nie prázdno: to prvé je stav domácnosti, to druhé stav jednotky, a zliať ich
/// by znamenalo tvrdiť, že zálohovanie funguje a nikto ho nepoužil.
async fn list_backups(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<backup::Backup>>, StatusCode> {
    household_owner(&headers, &state).await?;
    let directory = state
        .backup_dir
        .as_deref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    backup::list(directory).map(Json).map_err(|error| {
        tracing::error!(%error, "reading the backup listing failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })
}

/// ELYSIUM-483: ktorá verzia beží a čo sa pri štartoch dialo s databázou.
///
/// Snímky pred migráciou, návraty na staršiu verziu a obnovy zo zálohy sú
/// v jednom zozname. Vidí ho iba vlastník, rovnako ako zálohy.
async fn list_releases(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<upgrade::Releases>, StatusCode> {
    household_owner(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    upgrade::releases(&ledger, &state.app_version)
        .map(Json)
        .map_err(|error| {
            tracing::error!(%error, "reading the release audit failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// ELYSIUM-497: spotreba podľa zariadení a to, nakoľko jej možno veriť.
///
/// Iba vlastník: priebeh spotreby prezrádza, kedy je niekto doma.
async fn energy_overview(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<energy::Overview>, StatusCode> {
    household_owner(&headers, &state).await?;
    let devices = state.inventory.devices().await;
    let readings = state.inventory.energy().await;
    let rooms = state.ha_registry.snapshot().await;
    let ledger = state.ledger.lock().await;
    energy::overview(
        &ledger,
        &devices,
        &readings,
        &rooms,
        &state.sensitive_devices,
        Utc::now(),
    )
    .map(Json)
    .map_err(map_ledger_error)
}

type EnergyPlanRefusal = (StatusCode, Json<Value>);

/// Odmietnutie plánu s kódom, aby panel vedel povedať, čo chýba.
fn energy_plan_refusal(error: energy_plan::PlanError) -> EnergyPlanRefusal {
    use energy_plan::PlanError;
    let (status, code) = match &error {
        PlanError::InvalidTariff(_) => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_tariff"),
        PlanError::InvalidRequest(_) => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_plan_request"),
        PlanError::NoTariff => (StatusCode::CONFLICT, "energy_tariff_missing"),
        PlanError::TimeZoneUnknown => (StatusCode::CONFLICT, "time_zone_unknown"),
        PlanError::NotApprovable(_) => (StatusCode::CONFLICT, "energy_plan_not_approvable"),
        PlanError::NoPlan => (StatusCode::NOT_FOUND, "energy_plan_missing"),
        PlanError::Ledger(_) => {
            tracing::error!(%error, "energy plan failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    };
    let detail = match &error {
        PlanError::Ledger(_) => None,
        other => Some(other.to_string()),
    };
    (
        status,
        Json(serde_json::json!({ "error": code, "detail": detail })),
    )
}

/// ELYSIUM-497: tarifa domácnosti. 404, kým ju vlastník nezadá.
async fn energy_tariff(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<energy_plan::TariffView>, EnergyPlanRefusal> {
    household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    let ledger = state.ledger.lock().await;
    match energy_plan::load(&ledger, &state.household_id).map_err(energy_plan_refusal)? {
        Some(view) => Ok(Json(view)),
        None => Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "energy_tariff_missing", "detail": null })),
        )),
    }
}

async fn set_energy_tariff(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(tariff): Json<energy_plan::Tariff>,
) -> Result<Json<energy_plan::TariffView>, EnergyPlanRefusal> {
    let caller = household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    let ledger = state.ledger.lock().await;
    energy_plan::store(
        &ledger,
        &state.household_id,
        tariff,
        &caller.actor_id,
        Utc::now(),
    )
    .map(Json)
    .map_err(energy_plan_refusal)
}

/// ELYSIUM-497: náhľad plánu na 24 hodín. Nič nezapína ani nevypína.
async fn energy_plan_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<energy_plan::PreviewRequest>,
) -> Result<Json<energy_plan::Preview>, EnergyPlanRefusal> {
    household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    let devices = state.inventory.devices().await;
    let readings = state.inventory.energy().await;
    let rooms = state.ha_registry.snapshot().await;
    let ledger = state.ledger.lock().await;
    energy_plan::preview(
        &ledger,
        &state.household_id,
        &request,
        &devices,
        &readings,
        &rooms,
        &state.sensitive_devices,
        Utc::now(),
    )
    .map(Json)
    .map_err(energy_plan_refusal)
}

/// Spárované zariadenie Shelly a zdravie jeho spojenia.
#[derive(Serialize)]
struct ShellyView {
    #[serde(flatten)]
    paired: shelly::Paired,
    device_ids: Vec<String>,
    health: shelly::Health,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairShelly {
    host: String,
}

fn shelly_refusal(error: shelly::ShellyError) -> (StatusCode, Json<Value>) {
    use shelly::ShellyError;
    let (status, code) = match &error {
        ShellyError::InvalidHost => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_host"),
        ShellyError::Unreachable => (StatusCode::SERVICE_UNAVAILABLE, "shelly_unreachable"),
        ShellyError::DiscoveryUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "shelly_discovery_unavailable",
        ),
        ShellyError::AuthRequired => (StatusCode::CONFLICT, "shelly_auth_required"),
        ShellyError::Unsupported(_) => (StatusCode::UNPROCESSABLE_ENTITY, "shelly_unsupported"),
        ShellyError::Protocol | ShellyError::Refused(_) => {
            (StatusCode::BAD_GATEWAY, "shelly_protocol")
        }
        ShellyError::Ledger(_) => {
            tracing::error!(%error, "Shelly adapter failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    };
    let detail = match &error {
        ShellyError::Unsupported(reason) => Some(reason.clone()),
        _ => None,
    };
    (
        status,
        Json(serde_json::json!({ "error": code, "detail": detail })),
    )
}

async fn shelly_view(state: &AppState, paired: shelly::Paired) -> ShellyView {
    ShellyView {
        device_ids: paired
            .switches
            .iter()
            .map(|switch| shelly::device_id(&paired.shelly_id, *switch))
            .collect(),
        health: state.shelly.health(&paired.shelly_id).await,
        paired,
    }
}

/// ELYSIUM-476: spárované zariadenia Shelly a zdravie ich spojenia.
async fn shelly_devices(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ShellyView>>, (StatusCode, Json<Value>)> {
    household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    let paired =
        shelly::paired(&*state.ledger.lock().await, &state.household_id).map_err(shelly_refusal)?;
    let mut views = Vec::new();
    for item in paired {
        views.push(shelly_view(&state, item).await);
    }
    Ok(Json(views))
}

/// A bounded, read-only mDNS browse. Advertisements are untrusted until the
/// existing pairing flow verifies the selected address over Shelly RPC.
async fn discover_shelly(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<shelly::DiscoveryCandidate>>, (StatusCode, Json<Value>)> {
    household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    let candidates = tokio::task::spawn_blocking(shelly::discover_local)
        .await
        .map_err(|_| shelly_refusal(shelly::ShellyError::DiscoveryUnavailable))?
        .map_err(shelly_refusal)?;
    Ok(Json(candidates))
}

/// ELYSIUM-476: spáruje zariadenie Shelly podľa adresy v lokálnej sieti.
/// Zariadenie sa najprv prečíta; zapamätá sa, iba keď je Gen2+, bez hesla a
/// má aspoň jeden výstup.
async fn pair_shelly(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<PairShelly>,
) -> Result<(StatusCode, Json<ShellyView>), (StatusCode, Json<Value>)> {
    let caller = household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    let host = input.host.trim().to_owned();
    let probe = shelly::probe(&host).await.map_err(shelly_refusal)?;
    let paired = shelly::pair(
        &*state.ledger.lock().await,
        &state.household_id,
        &host,
        &probe,
        &caller.actor_id,
        Utc::now(),
    )
    .map_err(shelly_refusal)?;
    tracing::info!(shelly_id = %paired.shelly_id, model = %paired.model, "Shelly device paired");
    state
        .shelly
        .start(paired.clone(), state.inventory.clone())
        .await;
    Ok((StatusCode::CREATED, Json(shelly_view(&state, paired).await)))
}

/// ELYSIUM-476: zabudne zariadenie Shelly a odoberie jeho výstupy z inventára.
/// Povely a ich audit v ledgeri ostanú.
async fn unpair_shelly(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(shelly_id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    let removed = shelly::unpair(&*state.ledger.lock().await, &state.household_id, &shelly_id)
        .map_err(shelly_refusal)?;
    if !removed {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "shelly_not_paired", "detail": null })),
        ));
    }
    state.shelly.stop(&shelly_id, &state.inventory).await;
    tracing::info!(%shelly_id, "Shelly device unpaired");
    Ok(StatusCode::NO_CONTENT)
}

type MigrationRefusal = (StatusCode, Json<Value>);

fn migration_refusal(status: StatusCode, code: &str) -> MigrationRefusal {
    (
        status,
        Json(serde_json::json!({ "error": code, "detail": null })),
    )
}

fn migration_internal(error: LedgerError) -> MigrationRefusal {
    tracing::error!(%error, "HA migration failed");
    migration_refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
}

fn migration_read_refusal(error: ha_migration::MigrationError) -> MigrationRefusal {
    match error {
        ha_migration::MigrationError::Unavailable => {
            migration_refusal(StatusCode::SERVICE_UNAVAILABLE, "ha_unavailable")
        }
        ha_migration::MigrationError::Refused => {
            migration_refusal(StatusCode::BAD_GATEWAY, "ha_refused")
        }
    }
}

/// Schválené plány pravidiel, ktoré práve majú aktívny spúšťač.
fn active_rule_plans(ledger: &Ledger, household_id: &str) -> Result<Vec<Plan>, LedgerError> {
    let mut plans = Vec::new();
    for rule in rule_trigger::active_rules(ledger, household_id)? {
        if let Some((plan, _)) =
            plan_run::approved(ledger, household_id, &rule.plan_id, rule.revision)?
        {
            plans.push(plan);
        }
    }
    Ok(plans)
}

/// Plán z preloženej automatizácie. Ten istý obsah dostane tú istú revíziu,
/// iný obsah ďalšiu: schválená revízia sa nikdy neprepisuje.
fn migrated_plan(
    ledger: &Ledger,
    household_id: &str,
    rule: &PortableRule,
    approved_by: &str,
) -> Result<Plan, LedgerError> {
    let mut plan = Plan {
        schema_version: "1.0".to_owned(),
        kind: rule.kind.clone(),
        household_id: household_id.to_owned(),
        plan_id: rule.plan_id.clone(),
        revision: 1,
        actor: rule_plan::PlanActor {
            actor_type: ActorType::User,
            actor_id: approved_by.to_owned(),
        },
        trigger: rule.trigger.clone(),
        conditions: rule.conditions.clone(),
        steps: rule.steps.clone(),
    };
    if let Some(previous) = plan_run::latest_approved(ledger, household_id, &plan.plan_id)? {
        plan.revision = previous.revision;
        if serde_json::to_string(&previous)? != serde_json::to_string(&plan)? {
            plan.revision = previous.revision + 1;
        }
    }
    Ok(plan)
}

/// Automatizácia, ktorú vlastník potvrdzuje, s odtlačkom z náhľadu.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MigrationItem {
    entity_id: String,
    fingerprint: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MigrationMoveRequest {
    automations: Vec<MigrationItem>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MigrationReturnRequest {
    entity_ids: Vec<String>,
}

/// Najviac toľko automatizácií v jednom presune alebo návrate.
const MAX_MIGRATION_ITEMS: usize = 50;

fn migration_refused(refused: Vec<Value>) -> MigrationRefusal {
    (
        StatusCode::CONFLICT,
        Json(serde_json::json!({
            "error": "migration_not_confirmable",
            "detail": null,
            "automations": refused,
        })),
    )
}

fn valid_migration_request<'a>(entity_ids: impl Iterator<Item = &'a str>) -> bool {
    let entity_ids: Vec<&str> = entity_ids.collect();
    let unique: std::collections::BTreeSet<&str> = entity_ids.iter().copied().collect();
    !entity_ids.is_empty()
        && entity_ids.len() <= MAX_MIGRATION_ITEMS
        && unique.len() == entity_ids.len()
}

/// ELYSIUM-481: presunie potvrdené automatizácie z HA do Genesis.
///
/// Všetko sa najprv overí na čerstvom čítaní z HA. Ak čo len jedna
/// automatizácia nesedí s náhľadom, nezmení sa nič. Potom pre každú: Genesis
/// schváli pravidlo a až potom v HA vypne automatizáciu. Keď HA vypnutie
/// odmietne, pravidlo sa hneď zruší, aby nebežali dve kópie.
async fn ha_migration_move(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<MigrationMoveRequest>,
) -> Result<Json<Value>, MigrationRefusal> {
    let caller = household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    if !valid_migration_request(
        request
            .automations
            .iter()
            .map(|item| item.entity_id.as_str()),
    ) {
        return Err(migration_refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_migration_request",
        ));
    }
    let Some(ha_config) = state.ha_config.as_ref() else {
        return Err(migration_refusal(StatusCode::CONFLICT, "ha_not_configured"));
    };
    let snapshot = ha_migration::read(ha_config)
        .await
        .map_err(migration_read_refusal)?;
    let devices = state.inventory.devices().await;
    let rooms = state.ha_registry.snapshot().await;

    let confirmed = {
        let ledger = state.ledger.lock().await;
        let rules = active_rule_plans(&ledger, &state.household_id).map_err(migration_internal)?;
        let preview = ha_migration::preview(
            &snapshot,
            &devices,
            &rooms,
            &rules,
            &state.sensitive_devices,
            &state.household_id,
            Utc::now(),
        );
        let mut refused = Vec::new();
        let mut confirmed = Vec::new();
        for item in &request.automations {
            let moved = ha_migration::active_move(&ledger, &state.household_id, &item.entity_id)
                .map_err(migration_internal)?;
            let mapping = preview
                .automations
                .iter()
                .find(|mapping| mapping.entity_id == item.entity_id);
            let reason = match (mapping, moved) {
                (None, _) => Some("not_found"),
                (Some(_), Some(_)) => Some("already_moved"),
                (Some(mapping), None)
                    if mapping.fingerprint.as_deref() != Some(item.fingerprint.as_str()) =>
                {
                    Some("changed_since_preview")
                }
                (Some(mapping), None) if mapping.status != "importable" => Some(mapping.status),
                // Vypnutá automatizácia by v Genesis začala bežať.
                (Some(mapping), None) if !mapping.enabled => Some("disabled_in_ha"),
                (Some(mapping), None) => match &mapping.rule {
                    Some(rule) => {
                        confirmed.push((
                            item.entity_id.clone(),
                            item.fingerprint.clone(),
                            rule.clone(),
                        ));
                        None
                    }
                    None => Some("not_importable"),
                },
            };
            if let Some(reason) = reason {
                refused.push(serde_json::json!({"entity_id": item.entity_id, "reason": reason}));
            }
        }
        if !refused.is_empty() {
            return Err(migration_refused(refused));
        }
        confirmed
    };

    let mut outcomes = Vec::new();
    for (entity_id, fingerprint, rule) in confirmed {
        let started = {
            let ledger = state.ledger.lock().await;
            let plan = migrated_plan(&ledger, &state.household_id, &rule, &caller.actor_id)
                .map_err(migration_internal)?;
            match approve_triggered_plan(&state, &ledger, &plan, &caller.actor_id, &devices, &rooms)
            {
                Err(status) => Err(status),
                Ok(()) => ha_migration::begin_move(
                    &ledger,
                    &state.household_id,
                    &entity_id,
                    &plan.plan_id,
                    plan.revision,
                    &fingerprint,
                    &caller.actor_id,
                    Utc::now(),
                )
                .map(|move_id| (move_id, plan))
                .map_err(|error| {
                    tracing::error!(%error, "HA migration move not recorded");
                    StatusCode::INTERNAL_SERVER_ERROR
                }),
            }
        };
        let (move_id, plan) = match started {
            Ok(started) => started,
            Err(status) => {
                outcomes.push(serde_json::json!({
                    "entity_id": entity_id, "state": "not_moved",
                    "reason": "rule_refused", "status": status.as_u16(),
                }));
                continue;
            }
        };
        let switched = ha_migration::set_automation(ha_config, &entity_id, false).await;
        let ledger = state.ledger.lock().await;
        let (outcome, reason) = match switched {
            ha_migration::Switch::Applied => ("moved", None),
            // HA sa nezmenil: pravidlo sa zruší, aby nebežali dve kópie.
            ha_migration::Switch::NotApplied(reason) => {
                rule_trigger::deactivate(&ledger, &state.household_id, &plan.plan_id)
                    .map_err(migration_internal)?;
                ("move_failed", Some(reason))
            }
            // Nevie sa, či HA automatizáciu vypol. Pravidlo ostane: dve
            // kópie nastavia tú istú hodnotu, žiadna kópia by nenastavila nič.
            ha_migration::Switch::Unknown => ("moved", Some("ha_state_unverified")),
        };
        ha_migration::settle_move(&ledger, &move_id, outcome, reason)
            .map_err(migration_internal)?;
        tracing::info!(%entity_id, plan_id = %plan.plan_id, outcome, "HA automation moved");
        outcomes.push(serde_json::json!({
            "entity_id": entity_id, "move_id": move_id, "plan_id": plan.plan_id,
            "revision": plan.revision, "state": outcome, "reason": reason,
        }));
    }
    Ok(Json(serde_json::json!({ "automations": outcomes })))
}

/// ELYSIUM-481: vráti presunuté automatizácie do HA. Automatizácia sa v HA
/// najprv zapne a až potom sa v Genesis zruší spúšťač, takže ani chvíľu
/// nebeží nič. Schválené pravidlo ostane v histórii.
async fn ha_migration_return(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<MigrationReturnRequest>,
) -> Result<Json<Value>, MigrationRefusal> {
    let caller = household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    if !valid_migration_request(request.entity_ids.iter().map(String::as_str)) {
        return Err(migration_refusal(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_migration_request",
        ));
    }
    let Some(ha_config) = state.ha_config.as_ref() else {
        return Err(migration_refusal(StatusCode::CONFLICT, "ha_not_configured"));
    };
    let moves = {
        let ledger = state.ledger.lock().await;
        let mut moves = Vec::new();
        let mut refused = Vec::new();
        for entity_id in &request.entity_ids {
            match ha_migration::active_move(&ledger, &state.household_id, entity_id)
                .map_err(migration_internal)?
            {
                Some(moved) => moves.push(moved),
                None => {
                    refused.push(serde_json::json!({"entity_id": entity_id, "reason": "not_moved"}))
                }
            }
        }
        if !refused.is_empty() {
            return Err(migration_refused(refused));
        }
        moves
    };
    let mut outcomes = Vec::new();
    for moved in moves {
        let switched = ha_migration::set_automation(ha_config, &moved.entity_id, true).await;
        let ledger = state.ledger.lock().await;
        let (outcome, reason) = match switched {
            ha_migration::Switch::Applied => {
                rule_trigger::deactivate(&ledger, &state.household_id, &moved.plan_id)
                    .map_err(migration_internal)?;
                ha_migration::settle_return(&ledger, &moved.move_id, &caller.actor_id, Utc::now())
                    .map_err(migration_internal)?;
                ("returned", None)
            }
            // Pravidlo v Genesis ostáva, kým HA automatizáciu naozaj nezapne.
            ha_migration::Switch::NotApplied(reason) => ("not_returned", Some(reason)),
            ha_migration::Switch::Unknown => ("not_returned", Some("ha_state_unverified")),
        };
        tracing::info!(entity_id = %moved.entity_id, plan_id = %moved.plan_id, outcome, "HA automation return");
        outcomes.push(serde_json::json!({
            "entity_id": moved.entity_id, "move_id": moved.move_id, "plan_id": moved.plan_id,
            "state": outcome, "reason": reason,
        }));
    }
    Ok(Json(serde_json::json!({ "automations": outcomes })))
}

/// ELYSIUM-481: história presunov, najnovší prvý.
async fn ha_migration_moves(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ha_migration::Move>>, MigrationRefusal> {
    household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    let ledger = state.ledger.lock().await;
    ha_migration::moves(&ledger, &state.household_id)
        .map(Json)
        .map_err(migration_internal)
}

/// ELYSIUM-481: náhľad migrácie z Home Assistanta. Z HA iba číta
/// (`get_states`, `automation/config`) a nič nezapíše ani do Genesis.
async fn ha_migration_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<ha_migration::MigrationPreview>, MigrationRefusal> {
    household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    let Some(ha_config) = state.ha_config.as_ref() else {
        return Err(migration_refusal(StatusCode::CONFLICT, "ha_not_configured"));
    };
    // Bez zámku ledgeru: čítanie z HA môže trvať sekundy.
    let snapshot = ha_migration::read(ha_config)
        .await
        .map_err(migration_read_refusal)?;
    let devices = state.inventory.devices().await;
    let rooms = state.ha_registry.snapshot().await;
    let ledger = state.ledger.lock().await;
    let rules = active_rule_plans(&ledger, &state.household_id).map_err(migration_internal)?;
    Ok(Json(ha_migration::preview(
        &snapshot,
        &devices,
        &rooms,
        &rules,
        &state.sensitive_devices,
        &state.household_id,
        Utc::now(),
    )))
}

/// ELYSIUM-497: platný plán, jeho rozvrh, prechody a vyhodnotenie.
async fn energy_plan_view(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<energy_run::PlanView>, EnergyPlanRefusal> {
    household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    let devices = state.inventory.devices().await;
    let readings = state.inventory.energy().await;
    let rooms = state.ha_registry.snapshot().await;
    let ledger = state.ledger.lock().await;
    energy_plan_page(&state, &ledger, &devices, &readings, &rooms, Utc::now())
        .map(Json)
        .map_err(energy_plan_refusal)
}

/// Platný plán s rozvrhom, prechodmi a vyhodnotením.
fn energy_plan_page(
    state: &AppState,
    ledger: &Ledger,
    devices: &[ha::Device],
    readings: &[ha::EnergyReading],
    rooms: &RegistrySnapshot,
    now: DateTime<Utc>,
) -> Result<energy_run::PlanView, energy_plan::PlanError> {
    let plan =
        energy_run::active(ledger, &state.household_id)?.ok_or(energy_plan::PlanError::NoPlan)?;
    let overview = energy::overview(
        ledger,
        devices,
        readings,
        rooms,
        &state.sensitive_devices,
        now,
    )?;
    let pricing = energy_run::pricing(ledger, &state.household_id, rooms.time_zone.as_deref())?;
    energy_run::view(
        ledger,
        plan,
        &overview,
        pricing.as_ref(),
        &state.sensitive_devices,
        now,
    )
}

/// ELYSIUM-497: schváli plán. Náhľad sa spraví znova z tej istej požiadavky,
/// takže sa schváli to, čo platí teraz, nie to, čo platilo pri staršom náhľade.
async fn approve_energy_plan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<energy_plan::PreviewRequest>,
) -> Result<Json<energy_run::PlanView>, EnergyPlanRefusal> {
    let caller = household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    let devices = state.inventory.devices().await;
    let readings = state.inventory.energy().await;
    let rooms = state.ha_registry.snapshot().await;
    let ledger = state.ledger.lock().await;
    let now = Utc::now();
    let preview = energy_plan::preview(
        &ledger,
        &state.household_id,
        &request,
        &devices,
        &readings,
        &rooms,
        &state.sensitive_devices,
        now,
    )
    .map_err(energy_plan_refusal)?;
    energy_run::approve(
        &ledger,
        &state.household_id,
        &request.devices,
        &preview,
        &caller.actor_id,
        now,
    )
    .map_err(energy_plan_refusal)?;
    tracing::info!(actor_id = %caller.actor_id, "energy plan approved");
    energy_plan_page(&state, &ledger, &devices, &readings, &rooms, now)
        .map(Json)
        .map_err(energy_plan_refusal)
}

/// ELYSIUM-497: zastaví plán. Zariadenia nechá v stave, v akom sú.
async fn stop_energy_plan(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, EnergyPlanRefusal> {
    let caller = household_owner(&headers, &state)
        .await
        .map_err(|status| (status, Json(Value::Null)))?;
    let ledger = state.ledger.lock().await;
    let plan_id = energy_run::stop(&ledger, &state.household_id, &caller.actor_id, Utc::now())
        .map_err(energy_plan_refusal)?;
    tracing::info!(%plan_id, actor_id = %caller.actor_id, "energy plan stopped");
    Ok(Json(
        serde_json::json!({ "plan_id": plan_id, "stopped": true }),
    ))
}

/// Vlastník domácnosti. Párovanie ani odobranie prístupu nie je nič, čo by mal
/// robiť člen, hosť alebo služba.
async fn household_owner(headers: &HeaderMap, state: &AppState) -> Result<Principal, StatusCode> {
    let caller = principal(headers, state).await?;
    if caller.role != Role::Owner {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(caller)
}

fn map_identity_error(error: identity::IdentityError) -> StatusCode {
    tracing::error!(%error, "the credential store failed");
    StatusCode::INTERNAL_SERVER_ERROR
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpokenCommand {
    household_id: String,
    /// Text z rozpoznávania reči. Genesis neprijíma zvuk, takže pole pre audio
    /// neexistuje a telo, ktoré ho nesie, sa odmietne.
    transcript: String,
    idempotency_key: String,
    correlation_id: String,
    /// Opaque ID of a short conversation. No transcript is stored in it.
    session_id: Option<String>,
    /// Súhlas používateľa s uložením prepisu. Bez neho sa prepis neuloží.
    #[serde(default)]
    store_transcript: bool,
}

/// Hlasový povel pre jedno zariadenie.
///
/// Ide tou istou autorizáciou aj tým istým execution ledgerom ako panel; líši
/// sa len tým, že cieľ a hodnotu treba najprv odvodiť z prepisu. Nejednoznačný
/// povel sa nevykoná a odpoveď to priznáva stavovým kódom, nie iba telom.
async fn voice_command(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<SpokenCommand>,
) -> Result<(StatusCode, Json<voice::Outcome>), StatusCode> {
    let caller = authorized_speaker(&headers, &state, &input.household_id).await?;
    let transcript = input.transcript.trim();
    if transcript.is_empty() || transcript.chars().count() > MAX_TRANSCRIPT {
        return Err(StatusCode::BAD_REQUEST);
    }
    if input
        .session_id
        .as_deref()
        .is_some_and(|id| !voice_session::valid_session_id(id))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let now = Utc::now();
    if let Some(key) = voice::memory_query_key(transcript) {
        let ledger = state.ledger.lock().await;
        let value =
            voice_memory::get(&ledger, &state.household_id, key).map_err(map_ledger_error)?;
        let explanation = if value.is_some() {
            voice::Explanation {
                code: "memory_found",
                message: "Takto si pamätám názov obývačky.",
            }
        } else {
            voice::Explanation {
                code: "memory_forgotten",
                message: "Názov obývačky si nepamätám.",
            }
        };
        return Ok(answer(voice::Outcome::MemoryAnswer {
            key,
            value,
            explanation,
        }));
    }
    if voice::is_forget_request(transcript) {
        let session_id = input.session_id.as_deref().ok_or(StatusCode::BAD_REQUEST)?;
        let ledger = state.ledger.lock().await;
        voice_session::forget(&ledger, &state.household_id, session_id, &caller.actor_id)
            .map_err(map_ledger_error)?;
        return Ok(answer(voice::Outcome::Forgotten {
            explanation: voice::Explanation {
                code: voice::SESSION_FORGOTTEN,
                message: "Zabudol som kontext tejto relácie.",
            },
        }));
    }
    let ha_config = state
        .ha_config
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let mut ledger = state.ledger.lock().await;
    let resolution = if voice::is_room_reference(transcript) {
        let area = input
            .session_id
            .as_deref()
            .map(|session_id| {
                voice_session::area(
                    &ledger,
                    &state.household_id,
                    session_id,
                    &caller.actor_id,
                    now,
                )
            })
            .transpose()
            .map_err(map_ledger_error)?
            .flatten();
        let rooms = state.ha_registry.snapshot().await;
        let devices = state.inventory.devices().await;
        Some(match area {
            Some(area) if !rooms.partial => {
                let in_room: Vec<_> = rooms
                    .area_of_device
                    .iter()
                    .filter(|(_, device_area)| **device_area == area)
                    .map(|(device_id, _)| device_id.clone())
                    .collect();
                voice::resolve_in_room(transcript, &devices, &in_room)
            }
            _ => voice::unclear_session(voice::SESSION_CONTEXT_MISSING),
        })
    } else {
        None
    };
    let outcome = voice::execute_with_resolution(
        ha_config,
        &state.inventory,
        &mut ledger,
        &state.household_id,
        caller.clone(),
        &voice::Spoken {
            transcript: transcript.to_owned(),
            store_transcript: input.store_transcript,
            idempotency_key: input.idempotency_key,
            correlation_id: input.correlation_id,
        },
        &state.sensitive_devices,
        now,
        resolution,
    )
    .await
    .map_err(map_execution_error)?;
    if let (
        Some(session_id),
        voice::Outcome::Executed {
            intent: voice::Intent::SetPower { device_id, .. },
            ..
        },
    ) = (input.session_id.as_deref(), &outcome)
    {
        let rooms = state.ha_registry.snapshot().await;
        if let Some(area_id) = rooms.area_of_device.get(device_id) {
            voice_session::remember(
                &ledger,
                &state.household_id,
                session_id,
                &caller.actor_id,
                area_id,
                now,
            )
            .map_err(map_ledger_error)?;
        }
    }
    Ok(answer(outcome))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpokenConfirmation {
    household_id: String,
    confirmation_id: String,
}

/// Potvrdenie citlivej hlasovej akcie.
///
/// Potvrdenie platí raz, krátko a iba pre toho, kto o akciu požiadal. Zamietnutie
/// sa vracia s 422, nie 200, a do auditu ide presnejšie, než sa povie volajúcemu.
async fn voice_confirmation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<SpokenConfirmation>,
) -> Result<(StatusCode, Json<voice::Outcome>), StatusCode> {
    let caller = authorized_speaker(&headers, &state, &input.household_id).await?;
    if input.confirmation_id.is_empty() || input.confirmation_id.len() > MAX_CONFIRMATION_ID {
        return Err(StatusCode::BAD_REQUEST);
    }
    let ha_config = state
        .ha_config
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let mut ledger = state.ledger.lock().await;
    let outcome = voice::confirm(
        ha_config,
        &state.inventory,
        &mut ledger,
        &state.household_id,
        caller,
        &input.confirmation_id,
        Utc::now(),
    )
    .await
    .map_err(map_execution_error)?;
    Ok(answer(outcome))
}

/// Audit hlasových akcií: čo sa rozhodlo, kým a prečo.
///
/// Iba na čítanie, takže stačí ktorýkoľvek platný token. Odpoveď neobsahuje
/// prepis ani identifikátor potvrdenia — audit dokladá rozhodnutie, nie obsah.
async fn voice_audit(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<voice::AuditEvent>>, StatusCode> {
    principal(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    voice::audit_trail(&ledger, &state.household_id)
        .map(Json)
        .map_err(|error| {
            tracing::error!(%error, "reading the voice audit failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

async fn personal_privacy_principal(
    headers: &HeaderMap,
    state: &AppState,
) -> Result<Principal, StatusCode> {
    let caller = principal(headers, state).await?;
    if !matches!(caller.role, Role::Owner | Role::Member) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(caller)
}

async fn privacy_categories(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let caller = personal_privacy_principal(&headers, &state).await?;
    Ok(Json(serde_json::json!({"categories": [
        {"id":"voice_transcripts", "scope":"actor", "exportable":true,
         "erasable":true, "retention_days":privacy::TRANSCRIPT_RETENTION_DAYS},
        {"id":"voice_memory", "scope":"household", "exportable":caller.role == Role::Owner,
         "erasable":caller.role == Role::Owner, "endpoint":"/v1/voice/memory"},
        {"id":"operational_audit", "scope":"household", "exportable":false,
         "erasable":false, "reason":"required_for_command_and_incident_evidence"},
        {"id":"behavior_access", "scope":"household", "exportable":false,
         "erasable":false, "reason":"active_grants_and_relock_require_state"}
    ]})))
}

async fn export_personal_transcripts(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<privacy::Export>, StatusCode> {
    let caller = personal_privacy_principal(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    privacy::export_transcripts(&ledger, &state.household_id, &caller.actor_id, Utc::now())
        .map(Json)
        .map_err(map_ledger_error)
}

async fn erase_personal_transcripts(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<privacy::Erasure>, StatusCode> {
    let caller = personal_privacy_principal(&headers, &state).await?;
    let mut ledger = state.ledger.lock().await;
    privacy::erase_transcripts(
        &mut ledger,
        &state.household_id,
        &caller.actor_id,
        Utc::now(),
    )
    .map(Json)
    .map_err(map_ledger_error)
}

async fn personal_erasure_audit(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<privacy::ErasureAudit>>, StatusCode> {
    let caller = personal_privacy_principal(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    privacy::erasure_audit(&ledger, &state.household_id, &caller.actor_id)
        .map(Json)
        .map_err(map_ledger_error)
}

async fn next_voice_suggestion(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Option<proactive::Suggestion>>, StatusCode> {
    principal(&headers, &state).await?;
    let link = state.ha_link.status().await;
    let ledger = state.ledger.lock().await;
    proactive::claim(&ledger, &state.household_id, &link, Utc::now())
        .map(Json)
        .map_err(map_ledger_error)
}

async fn list_voice_memory(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<voice_memory::Export>, StatusCode> {
    household_owner(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    voice_memory::export(&ledger, &state.household_id)
        .map(Json)
        .map_err(map_ledger_error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoiceMemoryInput {
    kind: voice_memory::Kind,
    value: String,
    approved: bool,
}

async fn put_voice_memory(
    State(state): State<AppState>,
    Path(key): Path<String>,
    headers: HeaderMap,
    Json(input): Json<VoiceMemoryInput>,
) -> Result<Json<voice_memory::Export>, StatusCode> {
    household_owner(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    voice_memory::put(
        &ledger,
        &state.household_id,
        &key,
        input.kind,
        &input.value,
        input.approved,
    )
    .map_err(map_ledger_error)?;
    voice_memory::export(&ledger, &state.household_id)
        .map(Json)
        .map_err(map_ledger_error)
}

async fn delete_voice_memory(
    State(state): State<AppState>,
    Path(key): Path<String>,
    headers: HeaderMap,
) -> Result<Json<voice_memory::Export>, StatusCode> {
    household_owner(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    voice_memory::delete(&ledger, &state.household_id, Some(&key)).map_err(map_ledger_error)?;
    voice_memory::export(&ledger, &state.household_id)
        .map(Json)
        .map_err(map_ledger_error)
}

async fn clear_voice_memory(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<voice_memory::Export>, StatusCode> {
    household_owner(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    voice_memory::delete(&ledger, &state.household_id, None).map_err(map_ledger_error)?;
    voice_memory::export(&ledger, &state.household_id)
        .map(Json)
        .map_err(map_ledger_error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoiceProfileInput {
    child_profile: bool,
}

async fn update_voice_profile(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<VoiceProfileInput>,
) -> Result<Json<voice_memory::Export>, StatusCode> {
    household_owner(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    voice_memory::set_child_profile(&ledger, &state.household_id, input.child_profile)
        .map_err(map_ledger_error)?;
    voice_memory::export(&ledger, &state.household_id)
        .map(Json)
        .map_err(map_ledger_error)
}

/// Stavový kód k výsledku. Vykonaný povel alebo zabudnutie relácie je 200;
/// nejasný povel sa nesmie dať pochopiť ako hotovo.
fn answer(outcome: voice::Outcome) -> (StatusCode, Json<voice::Outcome>) {
    let status = match &outcome {
        voice::Outcome::MemoryAnswer { .. } => StatusCode::OK,
        voice::Outcome::Forgotten { .. } => StatusCode::OK,
        voice::Outcome::Executed { .. } => StatusCode::OK,
        voice::Outcome::ConfirmationRequired { .. } => StatusCode::ACCEPTED,
        voice::Outcome::Unclear(unclear) => {
            tracing::info!(reason = unclear.reason, "voice command not executed");
            StatusCode::UNPROCESSABLE_ENTITY
        }
        voice::Outcome::Refused { explanation } => {
            tracing::info!(reason = explanation.code, "voice command refused");
            StatusCode::UNPROCESSABLE_ENTITY
        }
    };
    (status, Json(outcome))
}

/// Zamietnutie ovládania. `attributable` je vyplnené len vtedy, keď token
/// platil — bez platného tokenu Genesis nevie, komu by zápis pripísal, a audit
/// od anonymných volajúcich by sa dal beztrestne nafúknuť.
struct ControlRefusal {
    status: StatusCode,
    attributable: Option<(String, &'static str)>,
}

/// Aktér, ktorý smie ovládať zariadenia v pilotnej domácnosti. Panel aj hlas
/// prechádzajú touto kontrolou a identitu aktéra určuje server.
async fn authorized_controller(
    headers: &HeaderMap,
    state: &AppState,
    household_id: &str,
) -> Result<Actor, ControlRefusal> {
    let caller = principal(headers, state)
        .await
        .map_err(|status| ControlRefusal {
            status,
            attributable: None,
        })?;
    if !caller.can_control_devices {
        return Err(ControlRefusal {
            status: StatusCode::FORBIDDEN,
            attributable: Some((caller.actor_id, voice::ROLE_NOT_PERMITTED)),
        });
    }
    if household_id != state.household_id {
        return Err(ControlRefusal {
            status: StatusCode::FORBIDDEN,
            attributable: Some((caller.actor_id, voice::OTHER_HOUSEHOLD)),
        });
    }
    Ok(Actor {
        actor_type: ActorType::User,
        actor_id: caller.actor_id,
    })
}

/// Autorizácia hlasovej akcie. Na rozdiel od panela sa pripísateľné zamietnutie
/// zapíše do auditu, aby sa dalo doložiť, že a prečo asistent odmietol.
async fn authorized_speaker(
    headers: &HeaderMap,
    state: &AppState,
    household_id: &str,
) -> Result<Actor, StatusCode> {
    match authorized_controller(headers, state, household_id).await {
        Ok(actor) => Ok(actor),
        Err(refusal) => {
            if let Some((actor_id, reason)) = refusal.attributable {
                let mut ledger = state.ledger.lock().await;
                voice::record_refusal(
                    &mut ledger,
                    &state.household_id,
                    &actor_id,
                    reason,
                    Utc::now(),
                );
            }
            Err(refusal.status)
        }
    }
}

async fn get_command(
    State(state): State<AppState>,
    Path(command_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Snapshot>, StatusCode> {
    principal(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    let snapshot = ledger
        .get(&command_id)
        .map_err(map_ledger_error)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if snapshot.request.household_id != state.household_id {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(snapshot))
}

/// Koľko povelov vydá prehľad naraz.
///
/// Snapshot sa deserializuje po jednom, takže strop je tu preto, aby odpoveď
/// nerástla s databázou — pilotná domácnosť ich za týždeň nazbiera viac, než sa
/// dá zmysluplne prečítať na jednej obrazovke.
const COMMAND_PAGE_DEFAULT: usize = 20;
const COMMAND_PAGE_LIMIT: usize = 50;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandPage {
    limit: Option<usize>,
}

/// A v1 wire `household` message (ELYSIUM-326).
#[derive(Serialize)]
struct ContractHousehold {
    schema_version: &'static str,
    kind: &'static str,
    household_id: String,
    name: String,
    time_zone: String,
}

/// The household as a v1 message. Name and time zone come from the Home
/// Assistant configuration; Genesis does not invent them, so until HA has
/// sent both the message does not exist yet (503).
async fn contract_household(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<ContractHousehold>, StatusCode> {
    principal(&headers, &state).await?;
    let rooms = state.ha_registry.snapshot().await;
    let (Some(name), Some(time_zone)) = (rooms.location_name, rooms.time_zone) else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    if !contract_v1_id(&state.household_id)
        || !contract_v1_text(&name, 160)
        || !contract_v1_text(&time_zone, 100)
    {
        return Err(StatusCode::BAD_GATEWAY);
    }
    Ok(Json(ContractHousehold {
        schema_version: "1.0",
        kind: "household",
        household_id: state.household_id.clone(),
        name,
        time_zone,
    }))
}

/// A v1 wire `observation` message: the latest known value of one
/// capability, with how far it can be trusted.
#[derive(Serialize)]
struct ContractObservation {
    schema_version: &'static str,
    kind: &'static str,
    household_id: String,
    device_id: String,
    capability_id: &'static str,
    value: Option<bool>,
    observed_at: String,
    received_at: String,
    quality: &'static str,
    source: String,
    correlation_id: String,
}

/// RFC 3339 in UTC with `Z`, as the v1 schema requires. HA reports offsets
/// such as `+00:00`; the instant stays the same.
fn contract_v1_time(raw: &str) -> Option<String> {
    DateTime::parse_from_rfc3339(raw).ok().map(|at| {
        at.with_timezone(&Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    })
}

fn state_source_name(source: &ha::StateSource) -> &'static str {
    match source {
        ha::StateSource::HaSnapshot => "ha_snapshot",
        ha::StateSource::HaEvent => "ha_event",
        ha::StateSource::DeviceSnapshot => "device_snapshot",
        ha::StateSource::DeviceEvent => "device_event",
    }
}

/// Current observations of every capability in the inventory.
///
/// * `fresh`: the provider reports the device online with a value,
/// * `stale`: a value is known but the device is not online,
/// * `unknown`: no value; `value` is then `null`, never a guessed `false`.
///
/// `correlation_id` is derived from device, time and value, so the same
/// observation always carries the same ID and a consumer can deduplicate it.
async fn contract_observations(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ContractObservation>>, StatusCode> {
    principal(&headers, &state).await?;
    let mut devices = state.inventory.devices().await;
    devices.sort_by(|left, right| left.device_id.cmp(&right.device_id));
    let messages = devices
        .into_iter()
        .map(|device| {
            let received_at = contract_v1_time(&device.received_at)?;
            let observed_at = match device.observed_at.as_deref() {
                Some(raw) => contract_v1_time(raw)?,
                None => received_at.clone(),
            };
            let source = format!(
                "{}:{}",
                device.provider,
                state_source_name(&device.state_source)
            );
            if !contract_v1_id(&state.household_id)
                || !contract_v1_id(&device.device_id)
                || !contract_v1_id(device.capability_id)
                || !contract_v1_text(&source, 80)
            {
                return None;
            }
            let quality = match (device.power, &device.availability) {
                (Some(_), ha::Availability::Online) => "fresh",
                (Some(_), _) => "stale",
                (None, _) => "unknown",
            };
            let digest = <sha2::Sha256 as sha2::Digest>::digest(
                format!(
                    "{}\n{}\n{}\n{:?}",
                    device.device_id, device.capability_id, observed_at, device.power
                )
                .as_bytes(),
            );
            let correlation_id = format!(
                "observation:{}",
                digest
                    .iter()
                    .take(16)
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            );
            Some(ContractObservation {
                schema_version: "1.0",
                kind: "observation",
                household_id: state.household_id.clone(),
                device_id: device.device_id,
                capability_id: device.capability_id,
                value: device.power,
                observed_at,
                received_at,
                quality,
                source,
                correlation_id,
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(StatusCode::BAD_GATEWAY)?;
    Ok(Json(messages))
}

/// A v1 wire `command` message: the ledger snapshot plus the time the intent
/// was accepted. The append-only event history stays in `/v1/commands/{id}`.
#[derive(Serialize)]
struct ContractCommand {
    schema_version: &'static str,
    kind: &'static str,
    household_id: String,
    command_id: String,
    device_id: String,
    capability_id: String,
    operation: &'static str,
    value: Value,
    actor: Actor,
    idempotency_key: String,
    correlation_id: String,
    requested_at: String,
    status: Status,
    status_changed_at: String,
    confirmation_level: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence: Option<genesis_core::ledger::Evidence>,
}

/// The household's latest commands as v1 messages, newest first.
async fn contract_commands(
    State(state): State<AppState>,
    Query(page): Query<CommandPage>,
    headers: HeaderMap,
) -> Result<Json<Vec<ContractCommand>>, StatusCode> {
    principal(&headers, &state).await?;
    let limit = page
        .limit
        .unwrap_or(COMMAND_PAGE_DEFAULT)
        .clamp(1, COMMAND_PAGE_LIMIT);
    let ledger = state.ledger.lock().await;
    let snapshots = ledger
        .recent(&state.household_id, limit)
        .map_err(map_ledger_error)?;
    let mut messages = Vec::with_capacity(snapshots.len());
    for snapshot in snapshots {
        let request = snapshot.request;
        // The intent was requested when the ledger accepted it: the first
        // event of the command.
        let requested_at = ledger
            .events(&request.command_id)
            .map_err(map_ledger_error)?
            .first()
            .and_then(|event| contract_v1_time(&event.at));
        let (Some(requested_at), Some(status_changed_at)) =
            (requested_at, contract_v1_time(&snapshot.status_changed_at))
        else {
            return Err(StatusCode::BAD_GATEWAY);
        };
        let ids_ok = [
            &request.household_id,
            &request.command_id,
            &request.device_id,
            &request.capability_id,
            &request.actor.actor_id,
            &request.idempotency_key,
            &request.correlation_id,
        ]
        .iter()
        .all(|id| contract_v1_id(id));
        let value_ok = matches!(
            request.value,
            Value::Bool(_) | Value::Number(_) | Value::String(_)
        );
        let evidence_ok = snapshot.evidence.as_ref().map_or(true, |evidence| {
            contract_v1_id(&evidence.reference) && contract_v1_time(&evidence.at).is_some()
        });
        if !ids_ok || !value_ok || !evidence_ok {
            return Err(StatusCode::BAD_GATEWAY);
        }
        let evidence = snapshot.evidence.map(|mut evidence| {
            evidence.at = contract_v1_time(&evidence.at).unwrap_or(evidence.at);
            evidence
        });
        messages.push(ContractCommand {
            schema_version: "1.0",
            kind: "command",
            household_id: request.household_id,
            command_id: request.command_id,
            device_id: request.device_id,
            capability_id: request.capability_id,
            operation: "set",
            value: request.value,
            actor: request.actor,
            idempotency_key: request.idempotency_key,
            correlation_id: request.correlation_id,
            requested_at,
            status: snapshot.status,
            status_changed_at,
            confirmation_level: snapshot.confirmation_level,
            reason: snapshot.reason,
            evidence,
        });
    }
    Ok(Json(messages))
}

/// Posledné povely domácnosti, najnovší prvý.
///
/// Bez tohto sa dá zistiť len stav povelu, ktorého identifikátor už niekto má.
/// Po obnovení panela alebo po reštarte jednotky ten identifikátor nikto nemá,
/// takže neistý povel by zostal ležať bez toho, aby o ňom niekto vedel.
async fn list_commands(
    State(state): State<AppState>,
    Query(page): Query<CommandPage>,
    headers: HeaderMap,
) -> Result<Json<Vec<Snapshot>>, StatusCode> {
    principal(&headers, &state).await?;
    let limit = page
        .limit
        .unwrap_or(COMMAND_PAGE_DEFAULT)
        .clamp(1, COMMAND_PAGE_LIMIT);
    let ledger = state.ledger.lock().await;
    let commands = ledger
        .recent(&state.household_id, limit)
        .map_err(map_ledger_error)?;
    Ok(Json(commands))
}

/// Pilotný jeden časový trigger. Toto iba zapíše definíciu; povel sa neposiela.
async fn register_rule_trigger(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(rule): Json<RuleTrigger>,
) -> Result<StatusCode, StatusCode> {
    household_owner(&headers, &state).await?;
    if rule.household_id != state.household_id {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    if let Trigger::DeviceState {
        device_id,
        capability_id,
        ..
    } = &rule.trigger
    {
        let devices = state.inventory.devices().await;
        let rooms = state.ha_registry.snapshot().await;
        let ledger = state.ledger.lock().await;
        physical_identity::observe(&ledger, &state.household_id, &devices, &rooms)
            .map_err(map_ledger_error)?;
        let validation_devices =
            physical_identity::with_physical_aliases(&ledger, &state.household_id, &devices)
                .map_err(map_ledger_error)?;
        let known = validation_devices.into_iter().any(|device| {
            device.device_id == device_id.as_str() && device.capability_id == capability_id.as_str()
        });
        if !known {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
    }
    let ledger = state.ledger.lock().await;
    rule_trigger::register(&ledger, &rule).map_err(map_ledger_error)?;
    Ok(StatusCode::CREATED)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TimelineQuery {
    device_id: Option<String>,
    limit: Option<usize>,
}

/// The device as the request names it (endpoint or physical ID), with the
/// physical ID it belongs to.
fn explained_target(
    state: &AppState,
    ledger: &Ledger,
    devices: &[ha::Device],
    rooms: &RegistrySnapshot,
    device_id: &str,
) -> Result<(ha::Device, Option<String>), StatusCode> {
    let identities = physical_identity::observe(ledger, &state.household_id, devices, rooms)
        .map_err(map_ledger_error)?;
    let device = physical_identity::resolve(ledger, &state.household_id, device_id, devices)
        .map_err(map_ledger_error)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let physical_id = identities
        .into_iter()
        .find(|identity| identity.endpoint_id == device.device_id)
        .map(|identity| identity.physical_id);
    Ok((device, physical_id))
}

/// Why a device is on or off (ELYSIUM-459): the command, rule or person
/// behind its last change, or an explicit "not known" with the reason.
async fn explain_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
) -> Result<Json<explain::Explanation>, StatusCode> {
    principal(&headers, &state).await?;
    let devices = state.inventory.devices().await;
    let rooms = state.ha_registry.snapshot().await;
    let ledger = state.ledger.lock().await;
    let (device, physical_id) = explained_target(&state, &ledger, &devices, &rooms, &device_id)?;
    explain::explain(
        &ledger,
        &state.household_id,
        &device,
        physical_id.as_deref(),
        10,
    )
    .map(Json)
    .map_err(map_ledger_error)
}

/// What happened in the home, newest first, optionally for one device.
async fn timeline(
    State(state): State<AppState>,
    Query(query): Query<TimelineQuery>,
    headers: HeaderMap,
) -> Result<Json<Vec<explain::TimelineEntry>>, StatusCode> {
    principal(&headers, &state).await?;
    let link = state.ha_link.status().await;
    let devices = state.inventory.devices().await;
    let rooms = state.ha_registry.snapshot().await;
    let ledger = state.ledger.lock().await;
    let target = match query.device_id.as_deref() {
        Some(device_id) => {
            let (device, physical_id) =
                explained_target(&state, &ledger, &devices, &rooms, device_id)?;
            Some((device.device_id, physical_id))
        }
        None => None,
    };
    explain::timeline(
        &ledger,
        &state.household_id,
        target
            .as_ref()
            .map(|(device_id, physical_id)| (device_id.as_str(), physical_id.as_deref())),
        Some(&link),
        &devices,
        query.limit.unwrap_or(explain::TIMELINE_DEFAULT),
    )
    .map(Json)
    .map_err(map_ledger_error)
}

async fn list_rule_fires(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<rule_trigger::Fire>>, StatusCode> {
    principal(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    rule_trigger::recent_fires(&ledger, &state.household_id)
        .map(Json)
        .map_err(map_ledger_error)
}

async fn export_rule(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(plan): Json<Plan>,
) -> Result<Json<PortableRule>, StatusCode> {
    household_owner(&headers, &state).await?;
    if plan.household_id != state.household_id {
        return Err(StatusCode::FORBIDDEN);
    }
    rule_portability::export(&plan)
        .map(Json)
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)
}

async fn preview_import(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(rule): Json<PortableRule>,
) -> Result<Json<rule_portability::ImportPreview>, StatusCode> {
    let owner = household_owner(&headers, &state).await?;
    let devices = state.inventory.devices().await;
    rule_portability::preview(
        rule,
        &state.household_id,
        rule_plan::PlanActor {
            actor_type: ActorType::User,
            actor_id: owner.actor_id,
        },
        &devices,
    )
    .map(Json)
    .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SimulationRequest {
    household_id: String,
    from: String,
    to: String,
    plans: Vec<Plan>,
}

async fn simulate_rules(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<SimulationRequest>,
) -> Result<Json<rule_simulation::Simulation>, StatusCode> {
    household_owner(&headers, &state).await?;
    if input.household_id != state.household_id {
        return Err(StatusCode::FORBIDDEN);
    }
    let parse_time = |raw: &str| {
        if !raw.ends_with('Z') {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        DateTime::parse_from_rfc3339(raw)
            .map(|at| at.with_timezone(&Utc))
            .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)
    };
    let from = parse_time(&input.from)?;
    let to = parse_time(&input.to)?;
    let ledger = state.ledger.lock().await;
    rule_simulation::simulate(&ledger, &state.household_id, &input.plans, from, to)
        .map(Json)
        .map_err(map_ledger_error)
}

#[derive(Serialize)]
struct Diagnostics {
    unit: UnitDiagnostics,
    home_assistant: LinkStatus,
    health: adapter_health::AdapterHealth,
}

#[derive(Serialize)]
struct UnitDiagnostics {
    /// Verzia app z obrazu, nie verzia crate (ELYSIUM-483). Crate je stále
    /// 0.1.0, takže podpora by inak nevedela, čo na jednotke beží.
    version: String,
    schema_version: i64,
    household_id: String,
    /// Či je prepojenie na Home Assistant vôbec nastavené. Jednotka bez neho
    /// nie je pokazená, len nespojená, a panel to má povedať inak.
    home_assistant_configured: bool,
}

/// Diagnostika je zámerne niečo iné než `/health`.
///
/// `/health` odpovedá na jednu otázku — či beží HTTP server — a musí zostať bez
/// tokenu, pretože ho volá watchdog Supervisora. Stav prepojenia na Home
/// Assistant sa z neho prečítať nedá a ani nemá: je to údaj o domácnosti, a
/// keby ho `/health` niesol, čítal by ho každý, kto sa dostane na port.
async fn issue_support_access(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<support_access::IssuedAccess>), StatusCode> {
    let owner = household_owner(&headers, &state).await?;
    let ledger = state.ledger.lock().await;
    let issued = support_access::issue(&ledger, &state.household_id, &owner.actor_id, Utc::now())
        .map_err(map_ledger_error)?;
    tracing::info!(access_id = %issued.access_id, "temporary support diagnostics approved");
    Ok((StatusCode::CREATED, Json(issued)))
}

async fn revoke_support_access(
    State(state): State<AppState>,
    Path(access_id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    household_owner(&headers, &state).await?;
    if !valid_opaque_id(&access_id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let ledger = state.ledger.lock().await;
    if support_access::revoke(&ledger, &state.household_id, &access_id, Utc::now())
        .map_err(map_ledger_error)?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

async fn support_diagnostics(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.as_bytes().strip_prefix(b"Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let allowed = {
        let ledger = state.ledger.lock().await;
        support_access::valid(&ledger, &state.household_id, token, Utc::now())
            .map_err(map_ledger_error)?
    };
    if !allowed {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let link = state.ha_link.status().await;
    Ok(Json(serde_json::json!({
        "unit_version": &*state.app_version,
        "home_assistant_state": link.state,
        "home_assistant_last_error_category": link.last_error,
        "last_inventory_at": link.last_inventory_at,
        "last_inventory_devices": link.last_inventory_devices
    })))
}

async fn diagnostics(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Diagnostics>, StatusCode> {
    principal(&headers, &state).await?;
    let link = state.ha_link.status().await;
    let devices = state.inventory.devices().await;
    Ok(Json(Diagnostics {
        unit: UnitDiagnostics {
            version: state.app_version.to_string(),
            schema_version: genesis_core::ledger::SCHEMA_VERSION,
            household_id: state.household_id.clone(),
            home_assistant_configured: state.ha_config.is_some(),
        },
        health: adapter_health::assess(&link, &devices),
        home_assistant: link,
    }))
}

async fn list_alerts(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<alerts::AlertFeed>, StatusCode> {
    principal(&headers, &state).await?;
    let link = state.ha_link.status().await;
    let ledger = state.ledger.lock().await;
    let grants = grant::overview(&ledger, &state.household_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let proactive =
        alerts::suggestions_enabled(&ledger, &state.household_id).map_err(map_ledger_error)?;
    let plan_incidents =
        plan_run::open_incidents(&ledger, &state.household_id).map_err(map_ledger_error)?;
    Ok(Json(alerts::build(
        &link,
        &grants,
        &plan_incidents,
        proactive,
    )))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AlertPreferencesInput {
    proactive_suggestions_enabled: bool,
}

async fn update_alert_preferences(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<AlertPreferencesInput>,
) -> Result<Json<alerts::AlertFeed>, StatusCode> {
    household_owner(&headers, &state).await?;
    let link = state.ha_link.status().await;
    let ledger = state.ledger.lock().await;
    alerts::set_suggestions_enabled(
        &ledger,
        &state.household_id,
        input.proactive_suggestions_enabled,
    )
    .map_err(map_ledger_error)?;
    let grants = grant::overview(&ledger, &state.household_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let plan_incidents =
        plan_run::open_incidents(&ledger, &state.household_id).map_err(map_ledger_error)?;
    Ok(Json(alerts::build(
        &link,
        &grants,
        &plan_incidents,
        input.proactive_suggestions_enabled,
    )))
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum DecisionOutcome {
    /// Zariadenie zmenu potvrdilo.
    Granted,
    /// Prístup je otvorený, ale potvrdenie zariadením nedorazilo. Zámerne to nie
    /// je „granted": Behavior má vidieť, že fyzický výsledok nikto nepotvrdil.
    GrantedUnconfirmed,
    /// Povel sa nevykonal. Prístup zostáva zavretý.
    NotExecuted,
    /// Every grant the revert closed is closed with the confirmation its
    /// decision required (ELYSIUM-487).
    Withdrawn,
    /// The revert was sent, but at least one grant is not confirmed closed: it
    /// stays `relock_pending` with an incident and Genesis keeps retrying within
    /// its limit. Behavior must not treat the access as removed.
    WithdrawnUnconfirmed,
    /// `revert` na zariadení, na ktorom Genesis nemá čo zavrieť.
    NothingToWithdraw,
    Refused,
}

/// Odpoveď Behavioru na jedno rozhodnutie.
///
/// Nesie aj odmietnutie, aj neistotu. Behavior nesmie z odpovede „prešlo to"
/// vyvodiť, že sa vo svete niečo stalo — to hovorí až `command.status`.
#[derive(Serialize)]
struct DecisionReceipt {
    decision_id: String,
    outcome: DecisionOutcome,
    /// Stabilný kód, na ktorý sa Behavior môže naviazať.
    reason_code: String,
    /// Detail k odmietnutiu. Nikdy neobsahuje tajomstvo — sú to vlastné texty
    /// kontraktu a grantov.
    detail: Option<String>,
    /// Stav prístupu po vykonaní, vrátane otvorených incidentov.
    access: Option<AccessState>,
    /// Snapshot povelu, ktorým sa to vykonalo, vrátane `unknown` a `failed`.
    command: Option<Snapshot>,
}

fn refused(
    status: StatusCode,
    decision_id: &str,
    reason_code: &str,
    detail: Option<String>,
) -> (StatusCode, Json<DecisionReceipt>) {
    (
        status,
        Json(DecisionReceipt {
            decision_id: decision_id.to_owned(),
            outcome: DecisionOutcome::Refused,
            reason_code: reason_code.to_owned(),
            detail,
            access: None,
            command: None,
        }),
    )
}

fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

/// Vykoná rozhodnutie Elysium Behavior.
///
/// Telo sa berie ako bajty, nie ako `Json`, pretože podpis pokrýva presne tie
/// bajty, ktoré prišli. Keby ho axum najprv rozparsoval a Genesis podpisoval
/// znovu poskladaný JSON, overenie by kontrolovalo niečo iné než to, čo
/// odosielateľ podpísal — a to je diera, nie kontrola.
async fn behavior_decision(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> (StatusCode, Json<DecisionReceipt>) {
    let now = Utc::now();
    let Some(channel) = state.behavior_channel.clone() else {
        return refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "",
            "behavior_channel_not_configured",
            None,
        );
    };
    let request = SignedRequest {
        key_id: header_value(&headers, "x-genesis-key-id"),
        timestamp: header_value(&headers, "x-genesis-timestamp"),
        signature: header_value(&headers, "x-genesis-signature"),
        path: behavior_channel::DECISIONS_PATH,
        body: &body,
    };
    if let Err(error) = channel.verify(&request, now) {
        // Loguje sa kategória. Ani podpis, ani telo, ani očakávaná hodnota:
        // z logu sa nemá dať zložiť platná požiadavka.
        tracing::warn!(
            reason = error.reason_code(),
            "a behavior decision was not accepted"
        );
        return refused(StatusCode::UNAUTHORIZED, "", error.reason_code(), None);
    }

    let Ok(raw) = std::str::from_utf8(&body) else {
        return refused(
            StatusCode::BAD_REQUEST,
            "",
            "decision_contract_invalid",
            Some("body is not UTF-8".to_owned()),
        );
    };
    let decision = match BehaviorDecision::parse(raw) {
        Ok(decision) => decision,
        Err(detail) => {
            return refused(
                StatusCode::BAD_REQUEST,
                "",
                "decision_contract_invalid",
                Some(detail),
            )
        }
    };
    let decision_id = decision.decision_id.to_string();

    if decision.household_id != state.household_id {
        return refused(
            StatusCode::FORBIDDEN,
            &decision_id,
            voice::OTHER_HOUSEHOLD,
            None,
        );
    }
    // Domácnosť môže mať viac jednotiek. Rozhodnutie adresované inej z nich sem
    // nepatrí, a bez tejto kontroly by ho táto jednotka vykonala.
    if let Some(unit) = state.central_unit_id.as_deref() {
        if decision.central_unit_id.to_string() != unit {
            return refused(
                StatusCode::FORBIDDEN,
                &decision_id,
                "other_central_unit",
                None,
            );
        }
    }
    // Genesis vykonáva jednu schopnosť. Rozhodnutie o inej sa nemá tváriť, že
    // prešlo.
    if decision.capability_id != "power" {
        return refused(
            StatusCode::CONFLICT,
            &decision_id,
            "capability_not_supported",
            Some(decision.capability_id.clone()),
        );
    }
    let Some(ha_config) = state.ha_config.clone() else {
        return refused(
            StatusCode::SERVICE_UNAVAILABLE,
            &decision_id,
            "home_assistant_not_configured",
            None,
        );
    };

    let mut ledger = state.ledger.lock().await;
    let executed = match decision.operation {
        Operation::Apply => {
            ha_command::apply_decision(&ha_config, &state.inventory, &mut ledger, &decision, now)
                .await
                .map(|grant| vec![grant])
        }
        Operation::Revert => {
            ha_command::withdraw_decision(&ha_config, &state.inventory, &mut ledger, &decision, now)
                .await
        }
    };
    let grants = match executed {
        Ok(grants) => grants,
        Err(error) => {
            let (status, reason) = map_grant_error(&error);
            tracing::warn!(%decision_id, reason, "a behavior decision was refused");
            return refused(status, &decision_id, reason, Some(error.to_string()));
        }
    };

    if grants.is_empty() {
        return (
            StatusCode::OK,
            Json(DecisionReceipt {
                decision_id,
                outcome: DecisionOutcome::NothingToWithdraw,
                reason_code: decision.reason_code,
                detail: None,
                access: None,
                command: None,
            }),
        );
    }

    // Prehľad sa číta pre prvý grant; `revert` ich môže zavrieť viac, ale povel
    // je jeden a stav prístupu je ten, o ktorý Behavior žiadal.
    let grant = &grants[0];
    let command_id = match decision.operation {
        Operation::Apply => Some(grant.unlock_command_id.clone()),
        Operation::Revert => grant.relock_command_id.clone(),
    };
    let command = command_id
        .as_deref()
        .and_then(|id| ledger.get(id).ok().flatten());
    let access = grant::access_state(&ledger, &grant.decision_id)
        .ok()
        .flatten();
    let outcome = match (&decision.operation, command.as_ref().map(|c| &c.status)) {
        (Operation::Revert, _) if grants.iter().all(|grant| !grant.state.is_open()) => {
            DecisionOutcome::Withdrawn
        }
        (Operation::Revert, _) => DecisionOutcome::WithdrawnUnconfirmed,
        (Operation::Apply, Some(Status::DeviceConfirmed)) => DecisionOutcome::Granted,
        (Operation::Apply, Some(Status::Failed)) => DecisionOutcome::NotExecuted,
        // `provider_confirmed`, `unknown`, aj povel, ktorý sa ešte nepohol: nikto
        // nepotvrdil, že sa zariadenie zmenilo.
        (Operation::Apply, _) => DecisionOutcome::GrantedUnconfirmed,
    };
    (
        StatusCode::OK,
        Json(DecisionReceipt {
            decision_id,
            outcome,
            reason_code: decision.reason_code,
            detail: None,
            access,
            command,
        }),
    )
}

/// Odmietnutie grantu na stav a stabilný kód.
fn map_grant_error(error: &grant::GrantError) -> (StatusCode, &'static str) {
    match error {
        // Zatvorené okno, protikladný grant a pokazený kontrakt sem prichádzajú
        // ako `Invalid`; pre Behavior je to jedna trieda — rozhodnutie sa
        // nevykonalo a dôvod je v detaile.
        grant::GrantError::Invalid(_) => (StatusCode::CONFLICT, "decision_not_applicable"),
        grant::GrantError::NotFound => (StatusCode::NOT_FOUND, "grant_not_found"),
        grant::GrantError::Ledger(LedgerError::IdempotencyConflict) => (
            StatusCode::CONFLICT,
            "idempotency_key_belongs_to_another_decision",
        ),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "unit_error"),
    }
}

fn map_execution_error(error: ExecutionError) -> StatusCode {
    match error {
        ExecutionError::UnknownDevice => StatusCode::NOT_FOUND,
        ExecutionError::NotExecutable => StatusCode::CONFLICT,
        ExecutionError::Ledger(error) => map_ledger_error(error),
    }
}

fn map_ledger_error(error: LedgerError) -> StatusCode {
    match error {
        LedgerError::Invalid(_) => StatusCode::BAD_REQUEST,
        LedgerError::IdempotencyConflict => StatusCode::CONFLICT,
        LedgerError::NotFound => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "ok",
        "service": "genesis-core",
        "version": &*state.app_version
    }))
}

/// Grant sa musí vrátiť späť aj vtedy, keď v čase expirácie nikto nevolá API,
/// takže zosúladenie beží z vlastného plánovača. Tik určuje, o koľko neskôr než
/// `expires_at` sa zariadenie zamkne a ako často sa skúša neistý relock; pilot
/// beží s jednou domácnosťou, takže prechod drží zámok ledgeru rovnako ako
/// obsluha povelu.
const RECONCILE_TICK: Duration = Duration::from_secs(30);

async fn privacy_retention_sweeper(ledger: Arc<Mutex<Ledger>>) {
    let mut ticker = tokio::time::interval(Duration::from_secs(3600));
    loop {
        ticker.tick().await;
        let ledger = ledger.lock().await;
        if let Err(error) = privacy::purge_expired(&ledger, Utc::now()) {
            tracing::warn!(%error, "privacy retention cleanup failed");
        }
    }
}

/// ELYSIUM-497: každých päť minút uloží vzorku senzorov výkonu a energie a
/// zmaže tie, ktorým uplynula retencia.
async fn energy_sampler(ledger: Arc<Mutex<Ledger>>, inventory: Inventory) {
    let mut ticker = tokio::time::interval(Duration::from_secs(energy::SAMPLE_EVERY_SECONDS));
    loop {
        ticker.tick().await;
        let readings = inventory.energy().await;
        let ledger = ledger.lock().await;
        let now = Utc::now();
        if !readings.is_empty() {
            if let Err(error) = energy::record(&ledger, &readings, now) {
                tracing::warn!(%error, "energy sample was not stored");
            }
        }
        if let Err(error) = energy::purge(&ledger, now) {
            tracing::warn!(%error, "energy retention cleanup failed");
        }
        if let Err(error) = energy_run::purge(&ledger, now) {
            tracing::warn!(%error, "energy plan action cleanup failed");
        }
    }
}

/// Ako často sa runner pozrie, či je na rade prechod energetického plánu.
const ENERGY_PLAN_TICK: Duration = Duration::from_secs(30);

/// ELYSIUM-497: vykonáva prechody schváleného energetického plánu.
async fn energy_plan_runner(state: AppState) {
    let mut ticker = tokio::time::interval(ENERGY_PLAN_TICK);
    loop {
        ticker.tick().await;
        if let Err(error) = run_energy_plan(&state, Utc::now()).await {
            tracing::warn!(%error, "energy plan pass failed");
        }
    }
}

/// Rozhodne každý prechod plánu, ktorý je na rade: povel cez tú istú cestu ako
/// panel, alebo zapísaný dôvod, prečo nie. Nikdy oboje, nikdy dvakrát.
async fn run_energy_plan(
    state: &AppState,
    now: DateTime<Utc>,
) -> Result<usize, energy_plan::PlanError> {
    let registry = state.ha_registry.snapshot().await;
    let due = {
        let ledger = state.ledger.lock().await;
        // Bez tarify alebo časového pásma sa rozvrh nedá spočítať. Prechody,
        // ktoré medzitým uplynú, sa zapíšu ako `missed`, keď sa dá.
        let Some(pricing) =
            energy_run::pricing(&ledger, &state.household_id, registry.time_zone.as_deref())?
        else {
            return Ok(0);
        };
        energy_run::due(&ledger, &state.household_id, &pricing, now)?
    };
    for transition in &due {
        let devices = state.inventory.devices().await;
        let mut ledger = state.ledger.lock().await;
        // Citlivé zariadenie sa overuje pri každom prechode: vlastník ho mohol
        // označiť až po schválení plánu.
        let refusal = if device_sensitive(state, &transition.device_id, &devices) {
            Some("safety_critical")
        } else if !plan_run::approver_active(&ledger, &state.household_id, &transition.approved_by)?
        {
            Some("approver_revoked")
        } else {
            None
        };
        let ha_config = match (refusal, state.ha_config.as_ref()) {
            (None, Some(ha_config)) => ha_config,
            (refusal, _) => {
                let reason = refusal.unwrap_or("ha_not_configured");
                tracing::info!(device_id = %transition.device_id, reason, "energy plan transition skipped");
                energy_run::skip(&ledger, transition, reason, now)?;
                continue;
            }
        };
        let command_id = format!("cmd:{}", Uuid::new_v4());
        if !energy_run::begin(&ledger, transition, &command_id, now)? {
            continue;
        }
        let request = CommandRequest {
            household_id: state.household_id.clone(),
            command_id,
            device_id: transition.device_id.clone(),
            capability_id: "power".to_owned(),
            value: Value::Bool(transition.power),
            // Povel nesie automatizáciu, nie vlastníka. So schválením ho spája
            // `plan_id` v aktérovi aj v korelácii.
            actor: Actor {
                actor_type: ActorType::Automation,
                actor_id: transition.plan_id.clone(),
            },
            idempotency_key: transition.idempotency_key(),
            correlation_id: transition.plan_id.clone(),
        };
        let (outcome, reason) = match ha_command::run_power_command(
            Some(ha_config),
            &state.inventory,
            &mut ledger,
            request,
        )
        .await
        {
            Ok(snapshot) => {
                tracing::info!(
                    device_id = %transition.device_id,
                    power = transition.power,
                    status = ?snapshot.status,
                    "energy plan transition sent"
                );
                ("sent", None)
            }
            // Odmietnuté skôr, než ledger povel prijal: nič sa neodoslalo.
            Err(ExecutionError::UnknownDevice) => ("skipped", Some("not_controllable")),
            Err(ExecutionError::NotExecutable) => ("skipped", Some("device_unavailable")),
            Err(error) => {
                tracing::warn!(%error, device_id = %transition.device_id, "energy plan command outcome cannot be proven");
                ("unknown", None)
            }
        };
        energy_run::finish(&ledger, transition, outcome, reason)?;
    }
    Ok(due.len())
}

async fn rule_trigger_sweeper(ledger: Arc<Mutex<Ledger>>, household_id: String) {
    let mut ticker = tokio::time::interval(RECONCILE_TICK);
    loop {
        ticker.tick().await;
        let ledger = ledger.lock().await;
        match rule_trigger::due(&ledger, &household_id, Utc::now()) {
            Ok(fires) => {
                for fire in fires {
                    tracing::info!(plan_id = %fire.plan_id, revision = fire.revision, "rule trigger claimed");
                }
            }
            Err(error) => tracing::warn!(%error, "rule trigger pass failed"),
        }
    }
}

/// How often claimed fires are picked up for a run.
const RULE_RUN_TICK: Duration = Duration::from_secs(5);

/// A fire is not run late: the owner approved "at 20:00" or "when the door
/// opens", not "whenever the unit is back".
const FIRE_GRACE_MINUTES: i64 = 10;

/// Runs claimed trigger fires of owner-approved plans (ELYSIUM-503).
async fn rule_run_executor(state: AppState) {
    let mut ticker = tokio::time::interval(RULE_RUN_TICK);
    loop {
        ticker.tick().await;
        if let Err(error) = execute_rule_fires(&state, Utc::now()).await {
            tracing::warn!(%error, "rule run pass failed");
        }
    }
}

/// Decides every claimed fire without an outcome: one run of the exact
/// approved revision, or a recorded reason why not. Never both, never twice.
async fn execute_rule_fires(state: &AppState, now: DateTime<Utc>) -> Result<usize, LedgerError> {
    let fires = {
        let ledger = state.ledger.lock().await;
        plan_run::unhandled_fires(&ledger, &state.household_id)?
    };
    for fire in &fires {
        // One broken fire must not hold back the others; it stays undecided
        // and is looked at again (or skipped as late) on the next pass.
        if let Err(error) = run_fire(state, fire, now).await {
            tracing::warn!(%error, plan_id = %fire.plan_id, "rule fire could not be decided");
        }
    }
    Ok(fires.len())
}

fn fire_time(fire: &rule_trigger::Fire) -> Option<DateTime<Utc>> {
    let raw = fire
        .occurrence_key
        .strip_prefix("at:")
        .unwrap_or(&fire.claimed_at);
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

fn skip_fire(ledger: &Ledger, fire: &rule_trigger::Fire, reason: &str) -> Result<(), LedgerError> {
    tracing::info!(plan_id = %fire.plan_id, revision = fire.revision, reason, "rule fire not run");
    plan_run::record_fire_outcome(ledger, fire, &format!("skipped:{reason}"), None)
}

async fn run_fire(
    state: &AppState,
    fire: &rule_trigger::Fire,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    let run_id = plan_run::run_id_for_fire(&fire.plan_id, fire.revision, &fire.occurrence_key);
    let devices = state.inventory.devices().await;
    let rooms = state.ha_registry.snapshot().await;
    let ledger = state.ledger.lock().await;
    // A run reserved just before a restart already decided this fire.
    if plan_run::get(&ledger, &state.household_id, &run_id)?.is_some() {
        return plan_run::record_fire_outcome(&ledger, fire, "run", Some(&run_id));
    }
    if !fire_time(fire).is_some_and(|at| now - at <= chrono::Duration::minutes(FIRE_GRACE_MINUTES))
    {
        return skip_fire(&ledger, fire, "missed_window");
    }
    let Some((plan, approved_by)) =
        plan_run::approved(&ledger, &state.household_id, &fire.plan_id, fire.revision)?
    else {
        return skip_fire(&ledger, fire, "not_approved");
    };
    if !plan_run::approver_active(&ledger, &state.household_id, &approved_by)? {
        return skip_fire(&ledger, fire, "approver_revoked");
    }
    physical_identity::observe(&ledger, &state.household_id, &devices, &rooms)?;
    let validation_devices =
        physical_identity::with_physical_aliases(&ledger, &state.household_id, &devices)?;
    let owner = Actor {
        actor_type: plan.actor.actor_type.clone(),
        actor_id: plan.actor.actor_id.clone(),
    };
    let order = match rule_plan::validate_approved(
        &plan,
        &state.household_id,
        &owner,
        Role::Owner,
        &validation_devices,
    ) {
        Ok(order) => order,
        Err(rejection) => return skip_fire(&ledger, fire, rejection.code()),
    };
    if touches_sensitive(state, &plan, &validation_devices) {
        return skip_fire(&ledger, fire, "sensitive_device");
    }
    let (_, created) = plan_run::start(&ledger, &run_id, &plan)?;
    plan_run::record_fire_outcome(&ledger, fire, "run", Some(&run_id))?;
    drop(ledger);
    if created {
        // The commands carry the automation, not the owner who approved it;
        // the run receipt links them to the plan and its revision.
        let actor = Actor {
            actor_type: ActorType::Automation,
            actor_id: run_id.clone(),
        };
        let receipt = execute_plan(
            state,
            state.ha_config.as_ref(),
            &run_id,
            &plan,
            &order,
            &actor,
        )
        .await?;
        tracing::info!(%run_id, plan_id = %fire.plan_id, state = %receipt.state, "rule fire ran");
    }
    Ok(())
}

async fn rule_state_listener(
    ledger: Arc<Mutex<Ledger>>,
    household_id: String,
    inventory: Inventory,
    registry: Registry,
    mut changes: mpsc::Receiver<ha::HaStateChange>,
) {
    while let Some(change) = changes.recv().await {
        let ledger = ledger.lock().await;
        let devices = inventory.devices().await;
        let rooms = registry.snapshot().await;
        let identities = match physical_identity::observe(&ledger, &household_id, &devices, &rooms)
        {
            Ok(identities) => identities,
            Err(error) => {
                tracing::warn!(%error, "observing physical identity failed");
                continue;
            }
        };
        let physical_id = identities
            .iter()
            .find(|identity| identity.endpoint_id == change.device_id)
            .map(|identity| identity.physical_id.as_str());
        let recycled =
            match physical_identity::endpoint_recycled(&ledger, &household_id, &change.device_id) {
                Ok(recycled) => recycled,
                Err(error) => {
                    tracing::warn!(%error, "checking provider endpoint reuse failed");
                    continue;
                }
            };
        let aliases = match physical_id
            .map(|physical_id| {
                physical_identity::endpoint_aliases(&ledger, &household_id, physical_id)
            })
            .transpose()
        {
            Ok(Some(aliases)) => aliases,
            Ok(None) => Vec::new(),
            Err(error) => {
                tracing::warn!(%error, "loading physical endpoint aliases failed");
                continue;
            }
        };
        let endpoint_origin = match rule_trigger::classify_origin(
            &ledger,
            &household_id,
            change.context_id.as_deref(),
            &change.device_id,
            change.new_value,
        ) {
            Ok(origin) => origin,
            Err(error) => {
                tracing::warn!(%error, "classifying HA state event failed");
                continue;
            }
        };
        let physical_origin = physical_id
            .map(|physical_id| {
                rule_trigger::classify_origin(
                    &ledger,
                    &household_id,
                    change.context_id.as_deref(),
                    physical_id,
                    change.new_value,
                )
            })
            .transpose();
        let physical_origin = match physical_origin {
            Ok(origin) => origin,
            Err(error) => {
                tracing::warn!(%error, "classifying physical state event failed");
                continue;
            }
        };
        let mut alias_origins = Vec::new();
        for alias in aliases.iter().filter(|alias| *alias != &change.device_id) {
            match rule_trigger::classify_origin(
                &ledger,
                &household_id,
                change.context_id.as_deref(),
                alias,
                change.new_value,
            ) {
                Ok(origin) => alias_origins.push(origin),
                Err(error) => {
                    tracing::warn!(%error, "classifying endpoint alias failed");
                    alias_origins.push(rule_trigger::EventOrigin::Unclassified);
                }
            }
        }
        let origin = if endpoint_origin == rule_trigger::EventOrigin::GenesisCommand
            || physical_origin == Some(rule_trigger::EventOrigin::GenesisCommand)
            || alias_origins.contains(&rule_trigger::EventOrigin::GenesisCommand)
        {
            rule_trigger::EventOrigin::GenesisCommand
        } else if endpoint_origin == rule_trigger::EventOrigin::Unclassified
            || physical_origin == Some(rule_trigger::EventOrigin::Unclassified)
            || alias_origins.contains(&rule_trigger::EventOrigin::Unclassified)
        {
            rule_trigger::EventOrigin::Unclassified
        } else {
            rule_trigger::EventOrigin::External
        };
        let observed = rule_trigger::StateChange {
            household_id: &household_id,
            device_id: &change.device_id,
            capability_id: "power",
            old_value: change.old_value,
            new_value: change.new_value,
            occurrence_key: change.context_id.as_deref(),
            origin,
        };
        let now = Utc::now();
        // Every change is kept for explanations (ELYSIUM-459), whatever its origin.
        if let Err(error) = explain::record(
            &ledger,
            &explain::Observation {
                household_id: &household_id,
                device_id: &change.device_id,
                physical_id: (!recycled).then_some(physical_id).flatten(),
                old_value: change.old_value,
                new_value: change.new_value,
                origin: match origin {
                    rule_trigger::EventOrigin::GenesisCommand => "genesis_command",
                    rule_trigger::EventOrigin::External => "external",
                    rule_trigger::EventOrigin::Unclassified => "unclassified",
                },
                initiator: change.initiator,
                context_id: change.context_id.as_deref(),
            },
            now,
        ) {
            tracing::warn!(%error, "recording HA state change for explanations failed");
        }
        if origin == rule_trigger::EventOrigin::External {
            if let Some(context_id) = change.context_id.as_deref() {
                if !recycled {
                    if let Err(error) = rule_simulation::record_external(
                        &ledger,
                        &household_id,
                        context_id,
                        &change.device_id,
                        change.old_value,
                        change.new_value,
                        now,
                    ) {
                        tracing::warn!(%error, "recording external HA change for simulation failed");
                    }
                }
                if let Some(physical_id) = physical_id {
                    if let Err(error) = rule_simulation::record_external(
                        &ledger,
                        &household_id,
                        context_id,
                        physical_id,
                        change.old_value,
                        change.new_value,
                        now,
                    ) {
                        tracing::warn!(%error, "recording physical state change failed");
                    }
                }
                for alias in aliases.iter().filter(|alias| *alias != &change.device_id) {
                    if let Err(error) = rule_simulation::record_external(
                        &ledger,
                        &household_id,
                        context_id,
                        alias,
                        change.old_value,
                        change.new_value,
                        now,
                    ) {
                        tracing::warn!(%error, "recording endpoint alias state change failed");
                    }
                }
            }
        }
        if !recycled {
            match rule_trigger::state_changed(&ledger, observed, now) {
                Ok(fires) => {
                    for fire in fires {
                        tracing::info!(plan_id = %fire.plan_id, revision = fire.revision, "state rule trigger claimed; no device action sent");
                    }
                }
                Err(error) => tracing::warn!(%error, "claiming HA state trigger failed"),
            }
        }
        if let Some(physical_id) = physical_id {
            let physical_event = rule_trigger::StateChange {
                household_id: &household_id,
                device_id: physical_id,
                capability_id: "power",
                old_value: change.old_value,
                new_value: change.new_value,
                occurrence_key: change.context_id.as_deref(),
                origin,
            };
            if let Err(error) = rule_trigger::state_changed(&ledger, physical_event, now) {
                tracing::warn!(%error, "claiming physical state trigger failed");
            }
        }
        for alias in aliases.iter().filter(|alias| *alias != &change.device_id) {
            let alias_event = rule_trigger::StateChange {
                household_id: &household_id,
                device_id: alias,
                capability_id: "power",
                old_value: change.old_value,
                new_value: change.new_value,
                occurrence_key: change.context_id.as_deref(),
                origin,
            };
            if let Err(error) = rule_trigger::state_changed(&ledger, alias_event, now) {
                tracing::warn!(%error, "claiming endpoint alias trigger failed");
            }
        }
    }
}

async fn reconcile_sweeper(config: HaConfig, inventory: Inventory, ledger: Arc<Mutex<Ledger>>) {
    let mut ticker = tokio::time::interval(RECONCILE_TICK);
    loop {
        ticker.tick().await;
        let mut ledger = ledger.lock().await;
        match ha_command::reconcile(&config, &inventory, &mut ledger, Utc::now()).await {
            Ok(settled) => {
                for grant in settled {
                    tracing::info!(
                        decision_id = %grant.decision_id,
                        state = ?grant.state,
                        "timed access reconciled"
                    );
                }
            }
            Err(error) => tracing::warn!(%error, "reconciliation pass failed"),
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::from_env()?;
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(config.log_filter)
        .init();

    // ELYSIUM-483: pred otvorením ledgeru snímok pred migráciou, návrat zo
    // novšej schémy alebo obnova nepoužiteľnej databázy. Čo z toho sa nedá
    // urobiť bezpečne, zastaví štart a databáza ostane nedotknutá.
    let prepared = upgrade::prepare(&upgrade::Options {
        ledger_path: &config.ledger_path,
        backup_dir: config.backup_dir.as_deref(),
        restore_backup: config.restore_backup.as_deref(),
        household_id: &config.household_id,
        now: Utc::now(),
    })
    .inspect_err(|error| tracing::error!(%error, "the database was not opened"))?;
    let mut opened = Ledger::open(&config.ledger_path)?;
    for event in upgrade::record_start(&mut opened, &prepared, &config.app_version, Utc::now())? {
        match event.event.as_str() {
            "restored" | "downgraded" | "rolled_back" | "restore_skipped" => tracing::warn!(
                event = %event.event,
                app_version = %event.app_version,
                previous = ?event.previous_app_version,
                artifact = ?event.artifact,
                detail = %event.detail,
                "database start event"
            ),
            _ => tracing::info!(
                event = %event.event,
                app_version = %event.app_version,
                previous = ?event.previous_app_version,
                artifact = ?event.artifact,
                "database start event"
            ),
        }
    }
    let ledger = Arc::new(Mutex::new(opened));

    // Po štarte nie je nič na ceste: prerušené povely sa priznajú ako neznáme a
    // grant sa radšej považuje za otvorený, než by zostal bez zámku. Beží to aj
    // bez Home Assistanta, pretože samo nič neposiela.
    for resumed in grant::resume(&mut *ledger.lock().await, Utc::now())? {
        tracing::warn!(
            decision_id = %resumed.decision_id,
            state = ?resumed.state,
            "timed access resumed after a restart"
        );
    }
    // Granty si svoje povely prevzali vyššie a spravili pri tom viac — incident
    // a rozhodnutie o stave grantu. Toto doberie ostatné, teda panel a hlas, aby
    // po reštarte nezostal otvorený povel, ktorý sa už nedokončí.
    for command_id in ledger.lock().await.adopt_interrupted(
        Actor {
            actor_type: ActorType::Service,
            actor_id: "genesis-core".to_owned(),
        },
        "interrupted_before_result",
    )? {
        tracing::warn!(%command_id, "command adopted as unknown after a restart");
    }
    let interrupted_runs = plan_run::adopt_interrupted(&*ledger.lock().await)?;
    if interrupted_runs > 0 {
        tracing::warn!(
            interrupted_runs,
            "plan runs adopted as unknown after a restart"
        );
    }

    let inventory = Inventory::new();
    tokio::spawn(privacy_retention_sweeper(Arc::clone(&ledger)));
    tokio::spawn(energy_sampler(Arc::clone(&ledger), inventory.clone()));
    tokio::spawn(rule_trigger_sweeper(
        Arc::clone(&ledger),
        config.household_id.clone(),
    ));
    let ha_config = HaConfig::from_env().map_err(std::io::Error::other)?;
    // Nenastavené prepojenie je iný stav než spadnuté. Jednotka bez HA tokenu
    // nie je pokazená a diagnostika to nesmie hlásiť ako poruchu.
    let ha_link = Link::new(if ha_config.is_some() {
        LinkState::Connecting
    } else {
        LinkState::NotConfigured
    });
    let ha_registry = Registry::new();
    let behavior_channel = BehaviorChannel::from_env()
        .map_err(std::io::Error::other)?
        .map(Arc::new);
    if let Some(channel) = behavior_channel.as_ref() {
        tracing::info!(key_id = channel.key_id(), "Behavior channel configured");
    }
    if let Some(ha_config) = ha_config.clone() {
        let (changes, receiver) = mpsc::channel(256);
        tokio::spawn(rule_state_listener(
            Arc::clone(&ledger),
            config.household_id.clone(),
            inventory.clone(),
            ha_registry.clone(),
            receiver,
        ));
        tokio::spawn(ha::run(
            ha_config.clone(),
            inventory.clone(),
            ha_registry.clone(),
            ha_link.clone(),
            changes,
        ));
        tokio::spawn(reconcile_sweeper(
            ha_config,
            inventory.clone(),
            Arc::clone(&ledger),
        ));
    }
    let listener = tokio::net::TcpListener::bind(config.bind_addr).await?;
    tracing::info!(address = %listener.local_addr()?, "Genesis core listening");
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let state = AppState {
        inventory,
        read_token: config.read_token,
        write_token: config.write_token,
        member_token: config.member_token,
        guest_token: config.guest_token,
        household_id: config.household_id,
        sensitive_devices: Arc::new(config.sensitive_devices),
        backup_dir: config.backup_dir.map(Arc::new),
        app_version: Arc::from(config.app_version.as_str()),
        panel_dir: config.panel_dir,
        panel_index: config.panel_index,
        ledger,
        ha_config,
        ha_link,
        ha_registry,
        behavior_channel,
        central_unit_id: env::var("GENESIS_CENTRAL_UNIT_ID").ok(),
        shelly: shelly::Adapter::default(),
    };
    // Spárované zariadenia Shelly majú vlastné spojenie a nečakajú na HA.
    let paired_shelly = shelly::paired(&*state.ledger.lock().await, &state.household_id)
        .map_err(std::io::Error::other)?;
    for paired in paired_shelly {
        state.shelly.start(paired, state.inventory.clone()).await;
    }
    tokio::spawn(rule_run_executor(state.clone()));
    tokio::spawn(energy_plan_runner(state.clone()));
    let router = with_ingress_guard(
        app(state),
        env::var("GENESIS_INGRESS_ONLY").ok().as_deref() == Some("true"),
    );
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
    })
    .await?;
    tracing::info!("Genesis core stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use futures_util::{SinkExt, StreamExt};
    use genesis_core::behavior_decision::BehaviorDecision;
    use tokio_tungstenite::{accept_async, tungstenite::Message};
    use tower::ServiceExt;

    fn test_state(read_token: Option<String>) -> AppState {
        AppState {
            inventory: Inventory::new(),
            read_token,
            write_token: None,
            member_token: None,
            guest_token: None,
            household_id: "pilot-home".to_owned(),
            sensitive_devices: Arc::new(Vec::new()),
            backup_dir: None,
            app_version: Arc::from("0.0.0-test"),
            panel_dir: None,
            panel_index: None,
            ledger: Arc::new(Mutex::new(Ledger::open(":memory:").unwrap())),
            ha_config: None,
            ha_link: Link::default(),
            ha_registry: Registry::new(),
            behavior_channel: None,
            central_unit_id: None,
            shelly: shelly::Adapter::default(),
        }
    }

    #[test]
    fn config_defaults_to_loopback() {
        let config = Config::from_values(None, None).unwrap();
        assert_eq!(config.bind_addr, "127.0.0.1:8080".parse().unwrap());
    }

    #[test]
    fn config_rejects_invalid_bind_address() {
        assert!(Config::from_values(Some("0.0.0.0"), None).is_err());
    }

    #[test]
    fn sensitive_devices_are_parsed_and_validated() {
        assert!(parse_sensitive_devices("").unwrap().is_empty());
        assert_eq!(
            parse_sensitive_devices(" ha:switch.boiler , ha:switch.gate ").unwrap(),
            ["ha:switch.boiler", "ha:switch.gate"]
        );
        // Čokoľvek, čo by ledger neprijal ako identifikátor, zastaví štart.
        assert!(parse_sensitive_devices("ha:switch.boiler, nie platné").is_err());
        assert!(parse_sensitive_devices("-leading").is_err());
    }

    #[test]
    fn config_rejects_invalid_log_filter() {
        assert!(Config::from_values(None, Some("[")).is_err());
    }

    #[tokio::test]
    async fn devices_require_token() {
        let state = test_state(Some("a".repeat(32)));
        let response = app(state.clone())
            .oneshot(
                Request::builder()
                    .uri("/v1/devices")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = app(state)
            .oneshot(
                Request::builder()
                    .uri("/v1/devices")
                    .header("authorization", format!("Bearer {}", "a".repeat(32)))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn v1_device_messages_are_authenticated_and_schema_shaped() {
        let token = "o".repeat(32);
        let mut state = test_state(None);
        state.write_token = Some(token.clone());
        state.inventory = Inventory::with(vec![pilot_light("ha:light.living", "Light")]);

        let (status, _) = call(
            state.clone(),
            "GET",
            "/v1/contracts/1.0/devices",
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, messages) = call(
            state.clone(),
            "GET",
            "/v1/contracts/1.0/devices",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            messages,
            serde_json::json!([{
                "schema_version": "1.0",
                "kind": "device",
                "household_id": "pilot-home",
                "device_id": "ha:light.living",
                "name": "Light",
                "provider": "home_assistant",
                "provider_device_ref": "light.living",
                "availability": "online"
            }])
        );
        let (status, panel_devices) = call(state, "GET", "/v1/devices", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(panel_devices[0]["power"], true);
    }

    /// ELYSIUM-326: domácnosť ako správa v1 vznikne až z konfigurácie HA;
    /// Genesis meno ani časové pásmo nevymýšľa.
    #[tokio::test]
    async fn v1_household_message_comes_from_the_home_assistant_configuration() {
        let token = "o".repeat(32);
        let mut state = test_state(None);
        state.write_token = Some(token.clone());
        let path = "/v1/contracts/1.0/household";
        assert_eq!(
            call(state.clone(), "GET", path, None, None).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(state.clone(), "GET", path, Some(&token), None).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        state.ha_registry = Registry::with(RegistrySnapshot {
            location_name: Some("Doma".to_owned()),
            time_zone: Some("Europe/Bratislava".to_owned()),
            ..Default::default()
        });
        let (status, message) = call(state, "GET", path, Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            message,
            serde_json::json!({
                "schema_version": "1.0",
                "kind": "household",
                "household_id": "pilot-home",
                "name": "Doma",
                "time_zone": "Europe/Bratislava"
            })
        );
    }

    /// ELYSIUM-326: pozorovanie povie hodnotu iba vtedy, keď ju poskytovateľ
    /// pozná; inak `unknown` s `null`, nikdy domyslené `false`.
    #[tokio::test]
    async fn v1_observations_carry_quality_and_never_guess_a_value() {
        let token = "o".repeat(32);
        let mut state = test_state(None);
        state.write_token = Some(token.clone());
        let mut living = pilot_light("ha:light.living", "Light");
        living.observed_at = Some("2026-09-30T11:05:00+02:00".to_owned());
        let mut lost = pilot_light("ha:light.hall", "Hall");
        lost.power = None;
        lost.availability = ha::Availability::Unknown;
        let mut unplugged = pilot_light("shelly:plus-1:switch:0", "Bojler");
        unplugged.provider = "shelly";
        unplugged.provider_device_ref = "plus-1:switch:0".to_owned();
        unplugged.availability = ha::Availability::Offline;
        unplugged.state_source = ha::StateSource::DeviceEvent;
        state.inventory = Inventory::with(vec![living, lost, unplugged]);

        let path = "/v1/contracts/1.0/observations";
        assert_eq!(
            call(state.clone(), "GET", path, None, None).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, messages) = call(state.clone(), "GET", path, Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        let summary: Vec<_> = messages
            .as_array()
            .unwrap()
            .iter()
            .map(|message| {
                (
                    message["device_id"].as_str().unwrap().to_owned(),
                    message["value"].clone(),
                    message["quality"].as_str().unwrap().to_owned(),
                    message["source"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "ha:light.hall".to_owned(),
                    Value::Null,
                    "unknown".to_owned(),
                    "home_assistant:ha_snapshot".to_owned()
                ),
                (
                    "ha:light.living".to_owned(),
                    Value::Bool(true),
                    "fresh".to_owned(),
                    "home_assistant:ha_snapshot".to_owned()
                ),
                (
                    "shelly:plus-1:switch:0".to_owned(),
                    Value::Bool(true),
                    "stale".to_owned(),
                    "shelly:device_event".to_owned()
                ),
            ]
        );
        let living = &messages[1];
        assert_eq!(living["schema_version"], "1.0");
        assert_eq!(living["kind"], "observation");
        assert_eq!(living["household_id"], "pilot-home");
        assert_eq!(living["capability_id"], "power");
        // Posun +02:00 sa prepočíta na UTC so `Z`, okamih ostane rovnaký.
        assert_eq!(living["observed_at"], "2026-09-30T09:05:00.000Z");
        assert_eq!(living["received_at"], "2026-09-30T09:05:00.000Z");
        let correlation = living["correlation_id"].as_str().unwrap();
        assert!(correlation.starts_with("observation:") && correlation.len() == 44);
        assert_eq!(living.as_object().unwrap().len(), 11);
        // To isté pozorovanie má pri ďalšom čítaní to isté ID.
        let (_, again) = call(state, "GET", path, Some(&token), None).await;
        assert_eq!(again[1]["correlation_id"], living["correlation_id"]);
    }

    /// ELYSIUM-326: povel ako správa v1 nesie stav z ledgeru, čas prijatia
    /// zámeru a dôkaz iba vtedy, keď ho ledger má.
    #[tokio::test]
    async fn v1_command_messages_mirror_the_ledger_snapshot() {
        let token = "o".repeat(32);
        let mut state = test_state(None);
        state.write_token = Some(token.clone());
        {
            let mut ledger = state.ledger.lock().await;
            let actor = Actor {
                actor_type: ActorType::User,
                actor_id: "pilot-owner".to_owned(),
            };
            for (id, value) in [("cmd:on", true), ("cmd:off", false)] {
                ledger
                    .accept(CommandRequest {
                        household_id: "pilot-home".to_owned(),
                        command_id: id.to_owned(),
                        device_id: "ha:light.living".to_owned(),
                        capability_id: "power".to_owned(),
                        value: Value::Bool(value),
                        actor: actor.clone(),
                        idempotency_key: format!("key-{id}"),
                        correlation_id: format!("corr-{id}"),
                    })
                    .unwrap();
                ledger
                    .transition(id, Status::Sent, actor.clone(), None, None)
                    .unwrap();
            }
            ledger
                .transition(
                    "cmd:on",
                    Status::ProviderConfirmed,
                    actor.clone(),
                    Some(genesis_core::ledger::Evidence {
                        kind: genesis_core::ledger::EvidenceKind::ProviderAck,
                        reference: "ctx-1".to_owned(),
                        at: "2026-12-07T18:00:00.000Z".to_owned(),
                    }),
                    None,
                )
                .unwrap();
            ledger
                .transition(
                    "cmd:off",
                    Status::Unknown,
                    actor,
                    None,
                    Some("result_unverified".to_owned()),
                )
                .unwrap();
        }
        let path = "/v1/contracts/1.0/commands";
        assert_eq!(
            call(state.clone(), "GET", path, None, None).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, messages) = call(state, "GET", path, Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        let messages = messages.as_array().unwrap();
        assert_eq!(messages.len(), 2);
        let by_id = |id: &str| {
            messages
                .iter()
                .find(|message| message["command_id"] == id)
                .unwrap()
                .clone()
        };
        let on = by_id("cmd:on");
        assert_eq!(on["schema_version"], "1.0");
        assert_eq!(on["kind"], "command");
        assert_eq!(on["operation"], "set");
        assert_eq!(on["value"], true);
        assert_eq!(on["status"], "provider_confirmed");
        assert_eq!(on["confirmation_level"], "provider");
        assert_eq!(
            on["actor"],
            serde_json::json!({"actor_type": "user", "actor_id": "pilot-owner"})
        );
        assert_eq!(
            on["evidence"],
            serde_json::json!({"kind": "provider_ack", "reference": "ctx-1", "at": "2026-12-07T18:00:00.000Z"})
        );
        assert!(on.get("reason").is_none());
        assert!(on["requested_at"].as_str().unwrap().ends_with('Z'));
        assert!(on["requested_at"].as_str().unwrap() <= on["status_changed_at"].as_str().unwrap());
        let off = by_id("cmd:off");
        assert_eq!(off["status"], "unknown");
        assert_eq!(off["reason"], "result_unverified");
        assert_eq!(off["confirmation_level"], "none");
        assert!(off.get("evidence").is_none());
    }

    #[tokio::test]
    async fn v1_device_messages_reject_values_outside_the_contract() {
        let token = "o".repeat(32);
        let mut state = test_state(None);
        state.write_token = Some(token.clone());
        state.inventory = Inventory::with(vec![pilot_light("ha:light.living", &"x".repeat(161))]);

        let (status, _) = call(
            state,
            "GET",
            "/v1/contracts/1.0/devices",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn v1_capabilities_match_the_live_boolean_power_inventory() {
        let token = "o".repeat(32);
        let mut state = test_state(None);
        state.write_token = Some(token.clone());
        state.inventory = Inventory::with(vec![pilot_light("ha:light.living", "Light")]);

        let (status, _) = call(
            state.clone(),
            "GET",
            "/v1/contracts/1.0/capabilities",
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, messages) = call(
            state,
            "GET",
            "/v1/contracts/1.0/capabilities",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            messages,
            serde_json::json!([{
                "schema_version": "1.0",
                "kind": "capability",
                "household_id": "pilot-home",
                "device_id": "ha:light.living",
                "capability_id": "power",
                "capability_type": "switch",
                "readable": true,
                "writable": true,
                "value_type": "boolean"
            }])
        );
    }

    #[tokio::test]
    async fn command_rejects_missing_token_and_other_household() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("w".repeat(32));
        let body = serde_json::json!({
            "household_id": "other-home",
            "device_id": "ha:light.living",
            "value": true,
            "idempotency_key": "idem-1",
            "correlation_id": "corr-1"
        })
        .to_string();
        let unauthorized = app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/commands")
                    .header("content-type", "application/json")
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        let forbidden = app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/commands")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {}", "w".repeat(32)))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn roles_are_enforced_by_api_and_bound_to_household() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        state.member_token = Some("m".repeat(32));
        state.guest_token = Some("g".repeat(32));
        for (token, role, controls) in [
            ("o".repeat(32), "owner", true),
            ("m".repeat(32), "member", true),
            ("g".repeat(32), "guest", false),
            ("r".repeat(32), "service", false),
        ] {
            let response = app(state.clone())
                .oneshot(
                    Request::builder()
                        .uri("/v1/me")
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            let me: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(me["role"], role);
            assert_eq!(me["household_id"], "pilot-home");
            assert_eq!(me["can_control_devices"], controls);
        }
        let body = serde_json::json!({
            "household_id": "pilot-home", "device_id": "ha:light.living",
            "value": true, "idempotency_key": "idem-role", "correlation_id": "corr-role"
        })
        .to_string();
        for token in ["g".repeat(32), "r".repeat(32)] {
            let response = app(state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/commands")
                        .header("content-type", "application/json")
                        .header("authorization", format!("Bearer {token}"))
                        .body(Body::from(body.clone()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        let response = app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/commands")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {}", "m".repeat(32)))
                    .body(Body::from(
                        serde_json::json!({
                            "household_id": "other-home", "device_id": "ha:light.living",
                            "value": true, "idempotency_key": "idem-other", "correlation_id": "corr-other"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    /// Otvorí grant priamo v ledgeri stavu, aby prehľad mal čo ukázať.
    async fn seed_grant(state: &AppState) -> String {
        let decision = BehaviorDecision::parse(
            &serde_json::json!({
                "schema_version": "1.0",
                "decision_id": "ff77bdb0-70af-4f2a-a913-76609b66761b",
                "issuer": "behavior-engine",
                "household_id": "pilot-home",
                "central_unit_id": "ad19a578-21e2-453f-a57c-1913350be34e",
                "subject_id": "64582f6b-38a5-48dd-9ed4-ae02949c7740",
                "device_id": "ha:light.living",
                "capability_id": "power",
                "requested_value": true,
                "operation": "apply",
                "valid_from": "2026-09-29T18:00:00Z",
                "expires_at": "2026-09-29T19:00:00Z",
                "reason_code": "goal_verified",
                "idempotency_key": "behavior:ff77bdb0",
                "required_confirmation": "device"
            })
            .to_string(),
        )
        .unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-09-29T18:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut ledger = state.ledger.lock().await;
        grant::open(&mut ledger, &decision, now)
            .unwrap()
            .decision_id
    }

    #[tokio::test]
    async fn access_overview_needs_a_token_and_shows_the_grant() {
        let state = test_state(Some("a".repeat(32)));
        let decision_id = seed_grant(&state).await;
        let unauthorized = app(state.clone())
            .oneshot(
                Request::builder()
                    .uri("/v1/access")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let response = app(state)
            .oneshot(
                Request::builder()
                    .uri("/v1/access")
                    .header("authorization", format!("Bearer {}", "a".repeat(32)))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let overview: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(overview[0]["grant"]["decision_id"], decision_id);
        assert_eq!(overview[0]["grant"]["state"], "granted");
        assert_eq!(overview[0]["required_confirmation"], "device");
        assert_eq!(overview[0]["close_attempts"], 0);
        assert!(overview[0]["last_confirmed"].is_null());
        assert_eq!(overview[0]["open_incidents"], serde_json::json!([]));
    }

    /// Vyžiadané zosúladenie je zásah do fyzického sveta domácnosti, takže
    /// rola sa kontroluje skôr než čokoľvek iné — aj skôr než to, či je vôbec
    /// Home Assistant nastavený. Člen nesmie z odpovede zistiť ani to.
    #[tokio::test]
    async fn requested_reconciliation_is_the_owners_and_nobody_elses() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        state.member_token = Some("m".repeat(32));
        state.guest_token = Some("g".repeat(32));
        let decision_id = seed_grant(&state).await;
        let path = format!("/v1/access/{decision_id}/reconcile");

        let (status, _) = call(state.clone(), "POST", &path, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        for token in ["m".repeat(32), "g".repeat(32), "r".repeat(32)] {
            let (status, _) = call(state.clone(), "POST", &path, Some(&token), None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "token {token} got through");
        }

        // Vlastník prejde autorizáciou a narazí až na to, že jednotka nemá
        // prepojenie na Home Assistanta. Bez neho sa fyzický stav zosúladiť
        // nedá a 503 je o tom pravda — nie 500 a nie predstieraný úspech.
        let (status, _) = call(state, "POST", &path, Some(&"o".repeat(32)), None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn requested_reconciliation_of_an_unknown_grant_is_not_found() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        state.ha_config = Some(HaConfig {
            websocket_url: "ws://127.0.0.1:1/api/websocket".to_owned(),
            token: "unused".to_owned(),
        });

        let (status, _) = call(
            state.clone(),
            "POST",
            "/v1/access/3f5a8c1e-0000-4000-8000-000000000000/reconcile",
            Some(&"o".repeat(32)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Neúnosne dlhý identifikátor sa nečíta a do ledgeru sa nedostane.
        let (status, _) = call(
            state,
            "POST",
            &format!("/v1/access/{}/reconcile", "a".repeat(MAX_DECISION_ID + 1)),
            Some(&"o".repeat(32)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// Grant, ktorého okno ešte platí, sa tlačidlom nedá zavrieť. Odpoveď to
    /// povie (`not_due`) a nesie stav, z ktorého panel prekreslí, čo naozaj je.
    #[tokio::test]
    async fn requested_reconciliation_does_not_shorten_a_valid_window() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        state.ha_config = Some(HaConfig {
            websocket_url: "ws://127.0.0.1:1/api/websocket".to_owned(),
            token: "unused".to_owned(),
        });
        let decision_id = seed_future_grant(&state).await;

        let (status, body) = call(
            state,
            "POST",
            &format!("/v1/access/{decision_id}/reconcile"),
            Some(&"o".repeat(32)),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["outcome"], "not_due");
        assert_eq!(body["access"]["grant"]["decision_id"], decision_id);
        assert_eq!(body["access"]["close_attempts"], 0);
    }

    /// Grant s oknom, ktoré v čase testu ešte neskončilo. `seed_grant` má
    /// pevné dátumy v minulosti, takže na „ešte platí" treba vlastný.
    async fn seed_future_grant(state: &AppState) -> String {
        let now = Utc::now();
        let decision = BehaviorDecision::parse(
            &serde_json::json!({
                "schema_version": "1.0",
                "decision_id": "7c1d2e3f-4a5b-4c6d-8e9f-0a1b2c3d4e5f",
                "issuer": "behavior-engine",
                "household_id": "pilot-home",
                "central_unit_id": "ad19a578-21e2-453f-a57c-1913350be34e",
                "subject_id": "64582f6b-38a5-48dd-9ed4-ae02949c7740",
                "device_id": "ha:light.living",
                "capability_id": "power",
                "requested_value": true,
                "operation": "apply",
                "valid_from": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                "expires_at": (now + chrono::TimeDelta::hours(2))
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                "reason_code": "goal_verified",
                "idempotency_key": "behavior:7c1d2e3f",
                "required_confirmation": "device"
            })
            .to_string(),
        )
        .unwrap();
        let mut ledger = state.ledger.lock().await;
        grant::open(&mut ledger, &decision, now)
            .unwrap()
            .decision_id
    }

    fn spoken_body(household_id: &str, transcript: &str) -> String {
        serde_json::json!({
            "household_id": household_id,
            "transcript": transcript,
            "idempotency_key": "voice-1",
            "correlation_id": "assist-1"
        })
        .to_string()
    }

    async fn post_voice(state: AppState, token: Option<&str>, body: String) -> StatusCode {
        let mut request = Request::builder()
            .method("POST")
            .uri("/v1/voice/commands")
            .header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        app(state)
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn approved_voice_memory_exports_deletes_and_changes_the_answer() {
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.guest_token = Some("g".repeat(32));
        let entry = serde_json::json!({"kind":"room_name","value":"Salón","approved":true});
        let (guest, _) = call(
            state.clone(),
            "PUT",
            "/v1/voice/memory/living_room_name",
            Some(&"g".repeat(32)),
            Some(entry.to_string()),
        )
        .await;
        assert_eq!(guest, StatusCode::FORBIDDEN);
        let unapproved = serde_json::json!({"kind":"room_name","value":"Salón","approved":false});
        let (bad, _) = call(
            state.clone(),
            "PUT",
            "/v1/voice/memory/living_room_name",
            Some(&"o".repeat(32)),
            Some(unapproved.to_string()),
        )
        .await;
        assert_eq!(bad, StatusCode::BAD_REQUEST);
        let (stored, _) = call(
            state.clone(),
            "PUT",
            "/v1/voice/memory/living_room_name",
            Some(&"o".repeat(32)),
            Some(entry.to_string()),
        )
        .await;
        assert_eq!(stored, StatusCode::OK);
        let (exported, memory) = call(
            state.clone(),
            "GET",
            "/v1/voice/memory/export",
            Some(&"o".repeat(32)),
            None,
        )
        .await;
        assert_eq!(exported, StatusCode::OK);
        assert_eq!(memory["items"][0]["value"], "Salón");
        assert_eq!(memory["external_transfer_enabled"], false);

        let question = serde_json::json!({
            "household_id":"pilot-home", "transcript":"Ako voláš obývačku",
            "idempotency_key":"voice:memory", "correlation_id":"assist:memory"
        });
        let (known, answer) = call(
            state.clone(),
            "POST",
            "/v1/voice/commands",
            Some(&"o".repeat(32)),
            Some(question.to_string()),
        )
        .await;
        assert_eq!(known, StatusCode::OK);
        assert_eq!(answer["value"], "Salón");
        let (deleted, _) = call(
            state.clone(),
            "DELETE",
            "/v1/voice/memory/living_room_name",
            Some(&"o".repeat(32)),
            None,
        )
        .await;
        assert_eq!(deleted, StatusCode::OK);
        let (forgotten, answer) = call(
            state.clone(),
            "POST",
            "/v1/voice/commands",
            Some(&"o".repeat(32)),
            Some(question.to_string()),
        )
        .await;
        assert_eq!(forgotten, StatusCode::OK);
        assert_eq!(answer["value"], Value::Null);
        assert_eq!(answer["explanation"]["code"], "memory_forgotten");
        assert!(state
            .ledger
            .lock()
            .await
            .recent("pilot-home", 10)
            .unwrap()
            .is_empty());

        let (profiled, profile) = call(
            state,
            "PUT",
            "/v1/voice/memory/profile",
            Some(&"o".repeat(32)),
            Some(serde_json::json!({"child_profile":true}).to_string()),
        )
        .await;
        assert_eq!(profiled, StatusCode::OK);
        assert_eq!(profile["child_profile"], true);
        assert_eq!(profile["external_transfer_enabled"], false);
    }

    #[tokio::test]
    async fn a_room_reference_targets_the_only_device_in_the_saved_room() {
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.ha_config = Some(HaConfig {
            websocket_url: "ws://127.0.0.1:1/api/websocket".into(),
            token: "unused".into(),
        });
        state.inventory = Inventory::with(vec![
            pilot_light("ha:light.living", "Obývačka svetlo"),
            pilot_light("ha:light.kitchen", "Kuchyňa svetlo"),
        ]);
        state.ha_registry = Registry::with(RegistrySnapshot {
            area_of_device: [
                ("ha:light.living".into(), "ha:living".into()),
                ("ha:light.kitchen".into(), "ha:kitchen".into()),
            ]
            .into(),
            ..Default::default()
        });
        voice_session::remember(
            &*state.ledger.lock().await,
            "pilot-home",
            "session:one",
            "pilot-owner",
            "ha:living",
            Utc::now(),
        )
        .unwrap();
        let request = serde_json::json!({
            "household_id":"pilot-home", "transcript":"Zhasni tam",
            "idempotency_key":"voice:room", "correlation_id":"assist:room",
            "session_id":"session:one"
        });
        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/voice/commands",
            Some(&"o".repeat(32)),
            Some(request.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["intent"]["device_id"], "ha:light.living");
        assert_eq!(body["command"]["status"], "failed");
        assert_eq!(
            state
                .ledger
                .lock()
                .await
                .recent("pilot-home", 10)
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn a_room_reference_with_two_devices_asks_without_a_command() {
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.ha_config = Some(HaConfig {
            websocket_url: "ws://127.0.0.1:1/api/websocket".into(),
            token: "unused".into(),
        });
        state.inventory = Inventory::with(vec![
            pilot_light("ha:light.one", "Prvé svetlo"),
            pilot_light("ha:light.two", "Druhé svetlo"),
        ]);
        state.ha_registry = Registry::with(RegistrySnapshot {
            area_of_device: [
                ("ha:light.one".into(), "ha:living".into()),
                ("ha:light.two".into(), "ha:living".into()),
            ]
            .into(),
            ..Default::default()
        });
        let now = Utc::now();
        voice_session::remember(
            &*state.ledger.lock().await,
            "pilot-home",
            "session:one",
            "pilot-owner",
            "ha:living",
            now,
        )
        .unwrap();
        let request = serde_json::json!({
            "household_id":"pilot-home", "transcript":"Zhasni tam",
            "idempotency_key":"voice:room", "correlation_id":"assist:room",
            "session_id":"session:one"
        });
        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/voice/commands",
            Some(&"o".repeat(32)),
            Some(request.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["reason"], voice::SEVERAL_MATCHING_DEVICES);
        assert_eq!(body["options"].as_array().unwrap().len(), 2);
        assert!(state
            .ledger
            .lock()
            .await
            .recent("pilot-home", 10)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn a_room_reference_without_context_asks_without_a_command_and_forget_succeeds() {
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.ha_config = Some(HaConfig {
            websocket_url: "ws://127.0.0.1:1/api/websocket".into(),
            token: "unused".into(),
        });
        let request = serde_json::json!({
            "household_id":"pilot-home", "transcript":"Zhasni tam",
            "idempotency_key":"voice:room", "correlation_id":"assist:room",
            "session_id":"session:one"
        });
        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/voice/commands",
            Some(&"o".repeat(32)),
            Some(request.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["reason"], voice::SESSION_CONTEXT_MISSING);
        assert!(state
            .ledger
            .lock()
            .await
            .recent("pilot-home", 10)
            .unwrap()
            .is_empty());

        let forget = serde_json::json!({
            "household_id":"pilot-home", "transcript":"Zabudni toto",
            "idempotency_key":"voice:forget", "correlation_id":"assist:forget",
            "session_id":"session:one"
        });
        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/voice/commands",
            Some(&"o".repeat(32)),
            Some(forget.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["outcome"], "forgotten");
        assert!(state
            .ledger
            .lock()
            .await
            .recent("pilot-home", 10)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn a_voice_command_needs_a_controlling_role_and_the_pilot_household() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        state.member_token = Some("m".repeat(32));
        state.guest_token = Some("g".repeat(32));
        let body = spoken_body("pilot-home", "zapni svetlo");

        assert_eq!(
            post_voice(state.clone(), None, body.clone()).await,
            StatusCode::UNAUTHORIZED
        );
        // Hlas nedáva viac práv než panel: guest ani service neovládajú zariadenia.
        for token in ["g".repeat(32), "r".repeat(32)] {
            assert_eq!(
                post_voice(state.clone(), Some(&token), body.clone()).await,
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            post_voice(
                state.clone(),
                Some(&"m".repeat(32)),
                spoken_body("other-home", "zapni svetlo")
            )
            .await,
            StatusCode::FORBIDDEN
        );
        // Owner prejde autorizáciou aj kontrolou vstupu a zastaví sa až na tom,
        // že Home Assistant nie je nakonfigurovaný.
        assert_eq!(
            post_voice(state, Some(&"o".repeat(32)), body).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn a_voice_body_cannot_carry_audio_or_an_unusable_transcript() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        let token = "o".repeat(32);

        // Genesis neprijíma zvuk, takže telo so zvukom nie je nepodstatné pole
        // navyše, ale zamietnutá požiadavka.
        let with_audio = serde_json::json!({
            "household_id": "pilot-home",
            "transcript": "zapni svetlo",
            "idempotency_key": "voice-1",
            "correlation_id": "assist-1",
            "audio": "UklGRg=="
        })
        .to_string();
        assert_eq!(
            post_voice(state.clone(), Some(&token), with_audio).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            post_voice(
                state.clone(),
                Some(&token),
                spoken_body("pilot-home", "   ")
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post_voice(
                state,
                Some(&token),
                spoken_body("pilot-home", &"a".repeat(MAX_TRANSCRIPT + 1))
            )
            .await,
            StatusCode::BAD_REQUEST
        );
    }

    async fn post_confirmation(state: AppState, token: Option<&str>, body: String) -> StatusCode {
        let mut request = Request::builder()
            .method("POST")
            .uri("/v1/voice/confirmations")
            .header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        app(state)
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap()
            .status()
    }

    async fn audit_trail(state: AppState, token: Option<&str>) -> (StatusCode, Value) {
        let mut request = Request::builder().uri("/v1/voice/audit");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = app(state)
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 8192).await.unwrap();
        let parsed = serde_json::from_slice(&body).unwrap_or(Value::Null);
        (status, parsed)
    }

    fn confirmation_body(household_id: &str, confirmation_id: &str) -> String {
        serde_json::json!({
            "household_id": household_id,
            "confirmation_id": confirmation_id
        })
        .to_string()
    }

    #[tokio::test]
    async fn a_confirmation_needs_a_controlling_role_and_a_usable_id() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        state.guest_token = Some("g".repeat(32));
        let body = confirmation_body("pilot-home", "5cf1d9f4-0000-4000-8000-000000000000");

        assert_eq!(
            post_confirmation(state.clone(), None, body.clone()).await,
            StatusCode::UNAUTHORIZED
        );
        // Potvrdiť citlivú akciu môže iba ten, kto smie ovládať zariadenia.
        assert_eq!(
            post_confirmation(state.clone(), Some(&"g".repeat(32)), body.clone()).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post_confirmation(
                state.clone(),
                Some(&"o".repeat(32)),
                confirmation_body("pilot-home", "")
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        // Owner prejde kontrolami a zastaví sa až na chýbajúcom Home Assistantovi.
        assert_eq!(
            post_confirmation(state, Some(&"o".repeat(32)), body).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn an_attributable_refusal_reaches_the_audit() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        state.guest_token = Some("g".repeat(32));
        let body = spoken_body("pilot-home", "zapni svetlo");

        // Bez tokenu Genesis nevie, komu by zápis pripísal, takže nezapíše nič.
        assert_eq!(
            post_voice(state.clone(), None, body.clone()).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            audit_trail(state.clone(), Some(&"r".repeat(32))).await.1,
            serde_json::json!([])
        );

        // Guest je zamietnutý a to sa dá doložiť.
        assert_eq!(
            post_voice(state.clone(), Some(&"g".repeat(32)), body).await,
            StatusCode::FORBIDDEN
        );
        let (status, trail) = audit_trail(state.clone(), Some(&"r".repeat(32))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(trail[0]["decision"], "refused");
        assert_eq!(trail[0]["reason"], "role_not_permitted");
        assert_eq!(trail[0]["actor_id"], "pilot-guest");
        assert!(trail[1].is_null());

        // Audit je chránený tokenom ako každé čítanie.
        assert_eq!(audit_trail(state, None).await.0, StatusCode::UNAUTHORIZED);
    }

    /// Jedna požiadavka s tokenom alebo bez neho, s telom alebo bez.
    async fn call(
        state: AppState,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<String>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let request = match body {
            Some(body) => request
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
            None => request.body(Body::empty()).unwrap(),
        };
        let response = app(state).oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 16384).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn dependency_graph_is_owner_only_and_marks_disconnected_ha_incomplete() {
        let owner = "o".repeat(32);
        let member = "m".repeat(32);
        let guest = "g".repeat(32);
        let mut state = test_state(None);
        state.write_token = Some(owner.clone());
        state.member_token = Some(member.clone());
        state.guest_token = Some(guest.clone());
        for token in [&member, &guest] {
            assert_eq!(
                call(state.clone(), "GET", "/v1/dependencies", Some(token), None)
                    .await
                    .0,
                StatusCode::FORBIDDEN
            );
        }
        let (status, graph) = call(state, "GET", "/v1/dependencies", Some(&owner), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(graph["complete"], false);
        let adapter = graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == "adapter:home_assistant")
            .unwrap();
        assert_eq!(adapter["state"], "not_configured");
        assert_eq!(
            graph["adapter_impacts"][0]["endpoint_ids"],
            serde_json::json!([])
        );
    }

    #[tokio::test]
    async fn support_access_needs_owner_consent_and_cannot_read_other_routes() {
        let owner = "o".repeat(32);
        let member = "m".repeat(32);
        let mut state = test_state(None);
        state.write_token = Some(owner.clone());
        state.member_token = Some(member.clone());
        assert_eq!(
            call(state.clone(), "GET", "/v1/support/diagnostics", None, None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/support/access",
                Some(&member),
                None
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        let (created, issued) = call(
            state.clone(),
            "POST",
            "/v1/support/access",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(created, StatusCode::CREATED);
        let token = issued["token"].as_str().unwrap();
        let access_id = issued["access_id"].as_str().unwrap();
        let (ok, diagnostic) = call(
            state.clone(),
            "GET",
            "/v1/support/diagnostics",
            Some(token),
            None,
        )
        .await;
        assert_eq!(ok, StatusCode::OK);
        assert!(diagnostic.get("home_assistant_state").is_some());
        assert!(diagnostic.get("household_id").is_none());
        assert_eq!(
            call(state.clone(), "GET", "/v1/inventory", Some(token), None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(
                state.clone(),
                "DELETE",
                &format!("/v1/support/access/{access_id}"),
                Some(&owner),
                None
            )
            .await
            .0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            call(state, "GET", "/v1/support/diagnostics", Some(token), None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn privacy_endpoints_require_a_household_member_and_keep_a_content_free_audit() {
        let owner = "o".repeat(32);
        let member = "m".repeat(32);
        let guest = "g".repeat(32);
        let mut state = test_state(None);
        state.write_token = Some(owner.clone());
        state.member_token = Some(member.clone());
        state.guest_token = Some(guest.clone());
        assert_eq!(
            call(state.clone(), "GET", "/v1/privacy/transcripts", None, None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(
                state.clone(),
                "GET",
                "/v1/privacy/transcripts",
                Some(&guest),
                None
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        let (status, categories) = call(
            state.clone(),
            "GET",
            "/v1/privacy/categories",
            Some(&member),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(categories["categories"][0]["id"], "voice_transcripts");
        assert_eq!(categories["categories"][1]["erasable"], false);
        let (status, export) = call(
            state.clone(),
            "GET",
            "/v1/privacy/transcripts",
            Some(&member),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(export["transcripts"], serde_json::json!([]));
        let (status, erased) = call(
            state.clone(),
            "DELETE",
            "/v1/privacy/transcripts",
            Some(&member),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(erased["affected_rows"], 0);
        let (status, audit) = call(
            state.clone(),
            "GET",
            "/v1/privacy/erasure-audit",
            Some(&member),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(audit.as_array().unwrap().len(), 1);
        assert!(audit[0].get("text").is_none());
        let (_, owner_audit) = call(
            state,
            "GET",
            "/v1/privacy/erasure-audit",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(owner_audit, serde_json::json!([]));
    }

    #[tokio::test]
    async fn only_owner_can_confirm_a_live_identity_proposal_without_removing_endpoints() {
        let owner = "o".repeat(32);
        let guest = "g".repeat(32);
        let mut state = test_state(None);
        state.write_token = Some(owner.clone());
        state.guest_token = Some(guest.clone());
        state.inventory = Inventory::with(vec![
            pilot_light("ha:light.one", "Lamp"),
            pilot_light("ha:switch.two", "Plug"),
        ]);
        let mut rooms = RegistrySnapshot::default();
        rooms
            .hardware_ref_of_device
            .insert("ha:light.one".into(), "ha:hardware-1".into());
        rooms
            .hardware_ref_of_device
            .insert("ha:switch.two".into(), "ha:hardware-1".into());
        state.ha_registry = Registry::with(rooms);
        let path = "/v1/device-identity/proposals";
        assert_eq!(
            call(state.clone(), "GET", path, Some(&guest), None).await.0,
            StatusCode::FORBIDDEN
        );
        let (status, before) = call(state.clone(), "GET", path, Some(&owner), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(before.as_array().unwrap().len(), 1);
        let merge = serde_json::json!({"keep_endpoint_id":"ha:light.one","join_endpoint_id":"ha:switch.two"}).to_string();
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/device-identity/merge",
                Some(&guest),
                Some(merge.clone())
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/device-identity/merge",
                Some(&owner),
                Some(merge.clone())
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/device-identity/merge",
                Some(&owner),
                Some(merge)
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
        let (_, inventory) = call(state.clone(), "GET", "/v1/inventory", Some(&owner), None).await;
        let devices = inventory["devices"].as_array().unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(
            devices[0]["physical_device_id"],
            devices[1]["physical_device_id"]
        );
        assert_eq!(devices[0]["device_id"], "ha:light.one");
        assert_eq!(devices[1]["device_id"], "ha:switch.two");
    }

    #[tokio::test]
    async fn physical_state_rule_fires_after_ha_entity_rename() {
        let owner = "o".repeat(32);
        let mut state = test_state(None);
        state.write_token = Some(owner.clone());
        state.inventory = Inventory::with(vec![pilot_light("ha:light.old", "Lamp")]);
        let mut original_rooms = RegistrySnapshot::default();
        original_rooms
            .source_key_of_device
            .insert("ha:light.old".into(), "ha:demo:uuid-1".into());
        state.ha_registry = Registry::with(original_rooms);
        let (_, inventory) = call(state.clone(), "GET", "/v1/inventory", Some(&owner), None).await;
        let physical_id = inventory["devices"][0]["physical_device_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let legacy_rule = serde_json::json!({"household_id":"pilot-home","plan_id":"plan:legacy",
            "revision":1,"trigger":{"type":"device_state","device_id":"ha:light.old",
            "capability_id":"power","value":true}})
        .to_string();
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/rule-triggers",
                Some(&owner),
                Some(legacy_rule)
            )
            .await
            .0,
            StatusCode::CREATED
        );

        state.inventory = Inventory::with(vec![pilot_light("ha:light.new", "Lamp")]);
        let mut renamed_rooms = RegistrySnapshot::default();
        renamed_rooms
            .source_key_of_device
            .insert("ha:light.new".into(), "ha:demo:uuid-1".into());
        state.ha_registry = Registry::with(renamed_rooms);
        let rule = serde_json::json!({"household_id":"pilot-home","plan_id":"plan:physical",
            "revision":1,"trigger":{"type":"device_state","device_id":physical_id,
            "capability_id":"power","value":true}})
        .to_string();
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/rule-triggers",
                Some(&owner),
                Some(rule)
            )
            .await
            .0,
            StatusCode::CREATED
        );
        let (sender, receiver) = mpsc::channel(1);
        let listener = tokio::spawn(rule_state_listener(
            state.ledger.clone(),
            state.household_id.clone(),
            state.inventory.clone(),
            state.ha_registry.clone(),
            receiver,
        ));
        sender
            .send(ha::HaStateChange {
                device_id: "ha:light.new".into(),
                old_value: Some(false),
                new_value: true,
                context_id: Some("ctx:external".into()),
                initiator: ha::ChangeInitiator::HaUser,
            })
            .await
            .unwrap();
        drop(sender);
        listener.await.unwrap();
        let ledger = state.ledger.lock().await;
        let fires = rule_trigger::recent_fires(&ledger, "pilot-home").unwrap();
        assert_eq!(fires.len(), 2);
        assert!(fires.iter().any(|fire| fire.plan_id == "plan:physical"));
        assert!(fires.iter().any(|fire| fire.plan_id == "plan:legacy"));
    }

    #[tokio::test]
    async fn the_owner_can_ask_why_a_light_is_on() {
        let owner = "o".repeat(32);
        let mut state = test_state(None);
        state.write_token = Some(owner.clone());
        state.inventory = Inventory::with(vec![pilot_light("ha:light.hall", "Hall")]);
        let (status, _) = call(
            state.clone(),
            "GET",
            "/v1/devices/ha:light.hall/explanation",
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, before) = call(
            state.clone(),
            "GET",
            "/v1/devices/ha:light.hall/explanation",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(before["cause"]["kind"], "unknown");
        assert_eq!(before["cause"]["reason"], "no_recorded_change");

        let (sender, receiver) = mpsc::channel(1);
        let listener = tokio::spawn(rule_state_listener(
            state.ledger.clone(),
            state.household_id.clone(),
            state.inventory.clone(),
            state.ha_registry.clone(),
            receiver,
        ));
        sender
            .send(ha::HaStateChange {
                device_id: "ha:light.hall".into(),
                old_value: Some(false),
                new_value: true,
                context_id: Some("ctx:from-the-app".into()),
                initiator: ha::ChangeInitiator::HaUser,
            })
            .await
            .unwrap();
        drop(sender);
        listener.await.unwrap();

        let (_, explanation) = call(
            state.clone(),
            "GET",
            "/v1/devices/ha:light.hall/explanation",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(explanation["cause"]["kind"], "external");
        assert_eq!(explanation["cause"]["initiator"], "ha_user");
        assert_eq!(
            explanation["summary"],
            "Turned on by a person in Home Assistant (app or dashboard), not by Genesis."
        );
        let (status, timeline) = call(
            state.clone(),
            "GET",
            "/v1/timeline?device_id=ha:light.hall&limit=5",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(timeline[0]["kind"], "state_change");
        assert_eq!(timeline[0]["status"], "external");
        assert_eq!(
            call(
                state,
                "GET",
                "/v1/devices/ha:light.missing/explanation",
                Some(&owner),
                None
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn legacy_rule_does_not_follow_a_recycled_endpoint_to_new_hardware() {
        let owner = "o".repeat(32);
        let mut state = test_state(None);
        state.write_token = Some(owner.clone());
        state.inventory = Inventory::with(vec![pilot_light("ha:light.same", "Old")]);
        let mut rooms = RegistrySnapshot::default();
        rooms
            .source_key_of_device
            .insert("ha:light.same".into(), "ha:light:demo:old".into());
        state.ha_registry = Registry::with(rooms);
        call(state.clone(), "GET", "/v1/inventory", Some(&owner), None).await;
        let rule = serde_json::json!({"household_id":"pilot-home","plan_id":"plan:old",
            "revision":1,"trigger":{"type":"device_state","device_id":"ha:light.same",
            "capability_id":"power","value":true}})
        .to_string();
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/rule-triggers",
                Some(&owner),
                Some(rule)
            )
            .await
            .0,
            StatusCode::CREATED
        );
        let mut new_rooms = RegistrySnapshot::default();
        new_rooms
            .source_key_of_device
            .insert("ha:light.same".into(), "ha:light:demo:new".into());
        state.ha_registry = Registry::with(new_rooms);
        let (sender, receiver) = mpsc::channel(1);
        let listener = tokio::spawn(rule_state_listener(
            state.ledger.clone(),
            state.household_id.clone(),
            state.inventory.clone(),
            state.ha_registry.clone(),
            receiver,
        ));
        sender
            .send(ha::HaStateChange {
                device_id: "ha:light.same".into(),
                old_value: Some(false),
                new_value: true,
                context_id: Some("ctx:external".into()),
                initiator: ha::ChangeInitiator::HaUser,
            })
            .await
            .unwrap();
        drop(sender);
        listener.await.unwrap();
        let ledger = state.ledger.lock().await;
        assert!(rule_trigger::recent_fires(&ledger, "pilot-home")
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn manual_plan_confirms_one_step_and_replay_sends_nothing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            socket
                .send(Message::Text(
                    serde_json::json!({"type":"auth_required"})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(
                    socket.next().await.unwrap().unwrap().to_text().unwrap()
                )
                .unwrap()["type"],
                "auth"
            );
            socket
                .send(Message::Text(
                    serde_json::json!({"type":"auth_ok"}).to_string().into(),
                ))
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(
                    socket.next().await.unwrap().unwrap().to_text().unwrap()
                )
                .unwrap()["type"],
                "subscribe_events"
            );
            socket
                .send(Message::Text(
                    serde_json::json!({"id":1,"type":"result","success":true})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            let command: Value =
                serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                    .unwrap();
            assert_eq!(command["service"], "turn_off");
            socket.send(Message::Text(serde_json::json!({"id":1,"type":"event","event":{"context":{"id":"ctx-plan"},"data":{"entity_id":"light.living","new_state":{"state":"off"}}}}).to_string().into())).await.unwrap();
            socket.send(Message::Text(serde_json::json!({"id":2,"type":"result","success":true,"result":{"context":{"id":"ctx-plan"},"response":null}}).to_string().into())).await.unwrap();
        });
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.inventory = Inventory::with(vec![pilot_light("ha:light.living", "Light")]);
        state.ha_config = Some(HaConfig {
            websocket_url: format!("ws://{address}/api/websocket"),
            token: "test-token".into(),
        });
        let body = serde_json::json!({
            "run_id": "run:one",
            "plan": {
                "schema_version":"1.0", "kind":"rule_plan", "household_id":"pilot-home",
                "plan_id":"plan:one", "revision":1,
                "actor":{"actor_type":"user","actor_id":"pilot-owner"},
                "trigger":{"type":"manual"}, "conditions":[],
                "steps":[{"step_id":"step:one","device_id":"ha:light.living","capability_id":"power",
                    "operation":"set","value":false,"depends_on":[],"required_role":"member",
                    "requires_confirmation":false,"on_failure":"stop"}]
            }
        }).to_string();
        let token = "o".repeat(32);
        let (created, first) = call(
            state.clone(),
            "POST",
            "/v1/plans/run",
            Some(&token),
            Some(body.clone()),
        )
        .await;
        assert_eq!(created, StatusCode::OK);
        assert_eq!(first["state"], "completed");
        assert_eq!(first["steps"][0]["outcome"], "device_confirmed");
        server.await.unwrap();
        let (again, duplicate) = call(
            state.clone(),
            "POST",
            "/v1/plans/run",
            Some(&token),
            Some(body),
        )
        .await;
        assert_eq!(again, StatusCode::OK);
        assert_eq!(duplicate, first);
        let (found, receipt) =
            call(state, "GET", "/v1/plans/runs/run:one", Some(&token), None).await;
        assert_eq!(found, StatusCode::OK);
        assert_eq!(receipt, first);
    }

    #[tokio::test]
    async fn portable_rule_round_trip_previews_missing_devices_without_activation() {
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.guest_token = Some("g".repeat(32));
        state.inventory = Inventory::with(vec![pilot_light("ha:light.living", "Light")]);
        let plan = serde_json::json!({
            "schema_version":"1.0", "kind":"rule_plan", "household_id":"pilot-home",
            "plan_id":"plan:portable", "revision":1,
            "actor":{"actor_type":"user","actor_id":"user:old"},
            "trigger":{"type":"device_state","device_id":"ha:switch.motion","capability_id":"power","value":true},
            "conditions":[], "steps":[{"step_id":"step:one","device_id":"ha:light.living",
                "capability_id":"power","operation":"set","value":true,"depends_on":[],
                "required_role":"member","requires_confirmation":false,"on_failure":"stop"}]
        });
        let (guest, _) = call(
            state.clone(),
            "POST",
            "/v1/plans/export",
            Some(&"g".repeat(32)),
            Some(plan.to_string()),
        )
        .await;
        assert_eq!(guest, StatusCode::FORBIDDEN);
        let (export_status, package) = call(
            state.clone(),
            "POST",
            "/v1/plans/export",
            Some(&"o".repeat(32)),
            Some(plan.to_string()),
        )
        .await;
        assert_eq!(export_status, StatusCode::OK);
        assert!(package.get("household_id").is_none());
        assert!(package.get("actor").is_none());
        let (preview_status, preview) = call(
            state.clone(),
            "POST",
            "/v1/plans/import/preview",
            Some(&"o".repeat(32)),
            Some(package.to_string()),
        )
        .await;
        assert_eq!(preview_status, StatusCode::OK);
        assert_eq!(preview["plan"]["trigger"], plan["trigger"]);
        assert_eq!(preview["plan"]["steps"], plan["steps"]);
        assert_eq!(preview["plan"]["household_id"], "pilot-home");
        assert_eq!(preview["missing_devices"][0], "ha:switch.motion");
        assert_eq!(preview["can_activate"], false);
        assert_eq!(preview["activated"], false);
        assert!(state
            .ledger
            .lock()
            .await
            .recent("pilot-home", 10)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn simulation_reports_conflict_without_sending_a_command() {
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.guest_token = Some("g".repeat(32));
        let moment = DateTime::parse_from_rfc3339("2026-12-03T19:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        rule_simulation::record_external(
            &*state.ledger.lock().await,
            "pilot-home",
            "ctx:external",
            "ha:switch.motion",
            Some(false),
            true,
            moment,
        )
        .unwrap();
        let plan = |id: &str, actor: &str, value: bool| {
            serde_json::json!({
                "schema_version":"1.0", "kind":"rule_plan", "household_id":"pilot-home",
                "plan_id":id, "revision":1, "actor":{"actor_type":"user","actor_id":actor},
                "trigger":{"type":"device_state","device_id":"ha:switch.motion","capability_id":"power","value":true},
                "conditions":[], "steps":[{"step_id":"step:light","device_id":"ha:light.living",
                    "capability_id":"power","operation":"set","value":value,"depends_on":[],
                    "required_role":"member","requires_confirmation":false,"on_failure":"stop"}]
            })
        };
        let body = serde_json::json!({
            "household_id":"pilot-home", "from":"2026-12-03T19:00:00Z", "to":"2026-12-03T19:00:00Z",
            "plans":[plan("plan:on", "user:alice", true), plan("plan:off", "user:bob", false)]
        })
        .to_string();
        let (guest, _) = call(
            state.clone(),
            "POST",
            "/v1/plans/simulate",
            Some(&"g".repeat(32)),
            Some(body.clone()),
        )
        .await;
        assert_eq!(guest, StatusCode::FORBIDDEN);
        let (status, result) = call(
            state.clone(),
            "POST",
            "/v1/plans/simulate",
            Some(&"o".repeat(32)),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["conflicts"].as_array().unwrap().len(), 1);
        assert_eq!(result["conflicts"][0]["sides"][0]["actor_id"], "user:alice");
        assert!(state
            .ledger
            .lock()
            .await
            .recent("pilot-home", 10)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn failed_first_step_stops_dependent_step() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            socket
                .send(Message::Text(
                    serde_json::json!({"type":"auth_required"})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            socket.next().await.unwrap().unwrap();
            socket
                .send(Message::Text(
                    serde_json::json!({"type":"auth_ok"}).to_string().into(),
                ))
                .await
                .unwrap();
            socket.next().await.unwrap().unwrap();
            socket
                .send(Message::Text(
                    serde_json::json!({"id":1,"type":"result","success":true})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            let command: Value =
                serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                    .unwrap();
            assert_eq!(command["target"]["entity_id"], "light.living");
            socket
                .send(Message::Text(
                    serde_json::json!({"id":2,"type":"result","success":false})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        });
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.inventory = Inventory::with(vec![
            pilot_light("ha:light.living", "Light"),
            pilot_light("ha:light.other", "Other"),
        ]);
        state.ha_config = Some(HaConfig {
            websocket_url: format!("ws://{address}/api/websocket"),
            token: "test-token".into(),
        });
        let body = serde_json::json!({
            "run_id": "run:fail", "plan": {
                "schema_version":"1.0", "kind":"rule_plan", "household_id":"pilot-home",
                "plan_id":"plan:two", "revision":1,
                "actor":{"actor_type":"user","actor_id":"pilot-owner"},
                "trigger":{"type":"manual"}, "conditions":[],
                "steps":[
                    {"step_id":"step:first","device_id":"ha:light.living","capability_id":"power",
                     "operation":"set","value":false,"depends_on":[],"required_role":"member",
                     "requires_confirmation":false,"on_failure":"stop"},
                    {"step_id":"step:second","device_id":"ha:light.other","capability_id":"power",
                     "operation":"set","value":false,"depends_on":["step:first"],"required_role":"member",
                     "requires_confirmation":false,"on_failure":"stop"}
                ]
            }
        }).to_string();
        let token = "o".repeat(32);
        let (status, receipt) = call(
            state.clone(),
            "POST",
            "/v1/plans/run",
            Some(&token),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(receipt["state"], "failed");
        assert_eq!(receipt["steps"].as_array().unwrap().len(), 1);
        assert_eq!(receipt["steps"][0]["outcome"], "failed");
        server.await.unwrap();
        assert_eq!(
            state
                .ledger
                .lock()
                .await
                .recent("pilot-home", 10)
                .unwrap()
                .len(),
            1
        );
    }

    /// What the fake Home Assistant does with the next `call_service`.
    #[derive(Clone)]
    enum FakeCall {
        Confirm,
        Reject,
        /// Someone flips this entity off and on again (same value, new HA
        /// context) before HA refuses the call.
        RejectAfterForeignChange(&'static str),
    }

    /// A Home Assistant WebSocket that keeps entity states with their last
    /// context, answers `get_states`, and applies scripted `call_service`s.
    #[derive(Clone)]
    struct FakeHa {
        states: Arc<std::sync::Mutex<BTreeMap<String, (bool, String)>>>,
        script: Arc<std::sync::Mutex<std::collections::VecDeque<FakeCall>>>,
        /// Connections to close right away: a command on them never leaves Genesis.
        drop_connections: Arc<std::sync::Mutex<usize>>,
        calls: Arc<std::sync::Mutex<Vec<(String, bool)>>>,
        /// Konfigurácia automatizácií pre `automation/config`. Automatizácia
        /// bez záznamu odpovie chybou, ako keď ju HA nevydá.
        automations: Arc<std::sync::Mutex<BTreeMap<String, Value>>>,
    }

    impl FakeHa {
        async fn start(states: &[(&str, bool)]) -> (Self, HaConfig) {
            let fake = FakeHa {
                states: Arc::new(std::sync::Mutex::new(
                    states
                        .iter()
                        .map(|(entity, on)| ((*entity).to_owned(), (*on, "ctx-initial".to_owned())))
                        .collect(),
                )),
                script: Arc::default(),
                drop_connections: Arc::default(),
                calls: Arc::default(),
                automations: Arc::default(),
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = fake.clone();
            tokio::spawn(async move {
                let mut serial = 0;
                while let Ok((stream, _)) = listener.accept().await {
                    {
                        let mut drops = server.drop_connections.lock().unwrap();
                        if *drops > 0 {
                            *drops -= 1;
                            drop(stream);
                            continue;
                        }
                    }
                    serial += 1;
                    tokio::spawn(server.clone().serve(stream, serial));
                }
            });
            (
                fake,
                HaConfig {
                    websocket_url: format!("ws://{address}/api/websocket"),
                    token: "test-token".into(),
                },
            )
        }

        async fn serve(self, stream: tokio::net::TcpStream, serial: usize) {
            let mut socket = accept_async(stream).await.unwrap();
            let text = |value: Value| Message::Text(value.to_string().into());
            socket
                .send(text(serde_json::json!({"type":"auth_required"})))
                .await
                .unwrap();
            socket.next().await.unwrap().unwrap();
            socket
                .send(text(serde_json::json!({"type":"auth_ok"})))
                .await
                .unwrap();
            while let Some(Ok(frame)) = socket.next().await {
                let Ok(message) = serde_json::from_str::<Value>(frame.to_text().unwrap_or(""))
                else {
                    continue;
                };
                match message["type"].as_str() {
                    Some("subscribe_events") => {
                        let reply =
                            serde_json::json!({"id":message["id"],"type":"result","success":true});
                        if socket.send(text(reply)).await.is_err() {
                            return;
                        }
                    }
                    Some("get_states") => {
                        let states: Vec<Value> = self
                            .states
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|(entity, (on, context))| {
                                serde_json::json!({
                                    "entity_id": entity,
                                    "state": if *on { "on" } else { "off" },
                                    "context": {"id": context}
                                })
                            })
                            .collect();
                        let reply = serde_json::json!({"id":message["id"],"type":"result","success":true,"result":states});
                        if socket.send(text(reply)).await.is_err() {
                            return;
                        }
                    }
                    Some("automation/config") => {
                        let config = self
                            .automations
                            .lock()
                            .unwrap()
                            .get(message["entity_id"].as_str().unwrap_or_default())
                            .cloned();
                        let reply = match config {
                            Some(config) => {
                                serde_json::json!({"id":message["id"],"type":"result","success":true,"result":{"config":config}})
                            }
                            None => {
                                serde_json::json!({"id":message["id"],"type":"result","success":false,"error":{"code":"not_found"}})
                            }
                        };
                        if socket.send(text(reply)).await.is_err() {
                            return;
                        }
                    }
                    Some("call_service") => {
                        let entity = message["target"]["entity_id"].as_str().unwrap().to_owned();
                        let on = message["service"] == "turn_on";
                        self.calls.lock().unwrap().push((entity.clone(), on));
                        let reply = self
                            .script
                            .lock()
                            .unwrap()
                            .pop_front()
                            .unwrap_or(FakeCall::Confirm);
                        match reply {
                            FakeCall::Reject | FakeCall::RejectAfterForeignChange(_) => {
                                if let FakeCall::RejectAfterForeignChange(other) = reply {
                                    if let Some(state) = self.states.lock().unwrap().get_mut(other)
                                    {
                                        state.1 = "ctx-wall-switch".to_owned();
                                    }
                                }
                                let reply =
                                    serde_json::json!({"id":2,"type":"result","success":false});
                                let _ = socket.send(text(reply)).await;
                                return;
                            }
                            FakeCall::Confirm => {
                                let context = format!("ctx-{serial}");
                                self.states
                                    .lock()
                                    .unwrap()
                                    .insert(entity.clone(), (on, context.clone()));
                                let result = serde_json::json!({"id":2,"type":"result","success":true,"result":{"context":{"id":context}}});
                                let event = serde_json::json!({"id":1,"type":"event","event":{
                                    "context":{"id":context},
                                    "data":{"entity_id":entity,"new_state":{"state":if on {"on"} else {"off"},"context":{"id":context}}}
                                }});
                                if socket.send(text(result)).await.is_err()
                                    || socket.send(text(event)).await.is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        fn power(&self, entity: &str) -> bool {
            self.states.lock().unwrap()[entity].0
        }
    }

    fn two_step_plan(run_id: &str, second_on_failure: &str) -> String {
        serde_json::json!({
            "run_id": run_id, "plan": {
                "schema_version":"1.0", "kind":"rule_plan", "household_id":"pilot-home",
                "plan_id":"plan:evening", "revision":1,
                "actor":{"actor_type":"user","actor_id":"pilot-owner"},
                "trigger":{"type":"manual"}, "conditions":[],
                "steps":[
                    {"step_id":"step:first","device_id":"ha:light.living","capability_id":"power",
                     "operation":"set","value":false,"depends_on":[],"required_role":"member",
                     "requires_confirmation":false,"on_failure":"stop"},
                    {"step_id":"step:second","device_id":"ha:light.other","capability_id":"power",
                     "operation":"set","value":false,"depends_on":["step:first"],"required_role":"member",
                     "requires_confirmation":false,"on_failure":second_on_failure}
                ]
            }
        })
        .to_string()
    }

    async fn plan_state(states: &[(&str, bool)]) -> (AppState, FakeHa) {
        let (fake, config) = FakeHa::start(states).await;
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.member_token = Some("m".repeat(32));
        state.inventory = Inventory::with(vec![
            pilot_light("ha:light.living", "Light"),
            pilot_light("ha:light.other", "Other"),
        ]);
        state.ha_config = Some(config);
        (state, fake)
    }

    #[tokio::test]
    async fn a_command_that_never_left_genesis_is_retried_as_a_new_command() {
        let (state, fake) = plan_state(&[("light.living", true), ("light.other", true)]).await;
        *fake.drop_connections.lock().unwrap() = 1;
        let (status, receipt) = call(
            state.clone(),
            "POST",
            "/v1/plans/run",
            Some(&"o".repeat(32)),
            Some(two_step_plan("run:retry", "stop")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(receipt["state"], "completed");
        assert_eq!(receipt["steps"][0]["outcome"], "device_confirmed");
        let actions = receipt["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["kind"], "retry");
        assert_eq!(actions[0]["outcome"], "device_confirmed");
        assert_eq!(actions[0]["command_id"], receipt["steps"][0]["command_id"]);
        // The first attempt stays in the ledger as provably not sent.
        let commands = state.ledger.lock().await.recent("pilot-home", 10).unwrap();
        assert_eq!(commands.len(), 3);
        assert!(commands
            .iter()
            .any(|command| command.reason.as_deref() == Some("ha_unavailable")));
        assert_eq!(fake.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_refused_command_is_not_retried() {
        let (state, fake) = plan_state(&[("light.living", true), ("light.other", true)]).await;
        fake.script.lock().unwrap().push_back(FakeCall::Reject);
        let (_, receipt) = call(
            state,
            "POST",
            "/v1/plans/run",
            Some(&"o".repeat(32)),
            Some(two_step_plan("run:refused", "stop")),
        )
        .await;
        assert_eq!(receipt["state"], "failed");
        assert!(receipt["actions"].as_array().unwrap().is_empty());
        assert!(receipt["incidents"].as_array().unwrap().is_empty());
        assert_eq!(fake.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_failed_step_undoes_earlier_steps_with_fresh_proof() {
        let (state, fake) = plan_state(&[("light.living", true), ("light.other", true)]).await;
        fake.script
            .lock()
            .unwrap()
            .extend([FakeCall::Confirm, FakeCall::Reject]);
        let (_, receipt) = call(
            state,
            "POST",
            "/v1/plans/run",
            Some(&"o".repeat(32)),
            Some(two_step_plan("run:undo", "compensate")),
        )
        .await;
        assert_eq!(receipt["state"], "compensated");
        let actions = receipt["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["kind"], "compensation");
        assert_eq!(actions[0]["step_id"], "step:first");
        assert_eq!(actions[0]["outcome"], "device_confirmed");
        assert!(receipt["incidents"].as_array().unwrap().is_empty());
        assert!(fake.power("light.living"));
        assert_eq!(
            *fake.calls.lock().unwrap(),
            [
                ("light.living".to_owned(), false),
                ("light.other".to_owned(), false),
                ("light.living".to_owned(), true)
            ]
        );
    }

    #[tokio::test]
    async fn a_foreign_change_leaves_the_run_unknown_with_a_critical_incident() {
        let (state, fake) = plan_state(&[("light.living", true), ("light.other", true)]).await;
        fake.script.lock().unwrap().extend([
            FakeCall::Confirm,
            FakeCall::RejectAfterForeignChange("light.living"),
        ]);
        let owner = "o".repeat(32);
        let (_, receipt) = call(
            state.clone(),
            "POST",
            "/v1/plans/run",
            Some(&owner),
            Some(two_step_plan("run:foreign", "compensate")),
        )
        .await;
        assert_eq!(receipt["state"], "unknown");
        assert_eq!(receipt["actions"][0]["kind"], "compensation_skipped");
        assert_eq!(receipt["actions"][0]["detail"], "foreign_change");
        assert_eq!(
            receipt["incidents"][0]["reason"],
            "compensation_unsafe:foreign_change"
        );
        // Nothing was sent to undo someone else's change.
        assert_eq!(fake.calls.lock().unwrap().len(), 2);
        assert!(!fake.power("light.living"));
        let (_, alerts) = call(state.clone(), "GET", "/v1/alerts", Some(&owner), None).await;
        let incident_id = receipt["incidents"][0]["incident_id"].as_str().unwrap();
        assert_eq!(alerts["critical"][0]["alert_id"], incident_id);
        let path = format!("/v1/plans/incidents/{incident_id}/resolve");
        assert_eq!(
            call(state.clone(), "POST", &path, Some(&"m".repeat(32)), None)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(state.clone(), "POST", &path, Some(&owner), None)
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        let (_, alerts) = call(state.clone(), "GET", "/v1/alerts", Some(&owner), None).await;
        assert!(alerts["critical"].as_array().unwrap().is_empty());
        let (_, run) = call(
            state,
            "GET",
            "/v1/plans/runs/run:foreign",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(run["state"], "unknown");
    }

    fn with_confirmation(body: &str, confirmation: &Value) -> String {
        let mut body: Value = serde_json::from_str(body).unwrap();
        body["confirmation_id"] = confirmation.clone();
        body.to_string()
    }

    fn preview_of(body: &str) -> String {
        let body: Value = serde_json::from_str(body).unwrap();
        serde_json::json!({"plan": body["plan"]}).to_string()
    }

    #[tokio::test]
    async fn a_scene_is_previewed_and_a_sensitive_step_runs_only_once_confirmed() {
        let (mut state, fake) = plan_state(&[("light.living", true), ("light.other", true)]).await;
        state.sensitive_devices = Arc::new(vec!["ha:light.other".into()]);
        let owner = "o".repeat(32);
        let run = two_step_plan("run:sensitive", "stop");
        let (status, preview) = call(
            state.clone(),
            "POST",
            "/v1/plans/preview",
            Some(&owner),
            Some(preview_of(&run)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(preview["verdict"], "needs_confirmation");
        assert_eq!(
            preview["order"],
            serde_json::json!(["step:first", "step:second"])
        );
        assert_eq!(preview["steps"][0]["current"], true);
        assert_eq!(preview["steps"][0]["target"], false);
        assert_eq!(preview["steps"][0]["effect"], "change");
        assert_eq!(preview["steps"][1]["sensitive"], true);
        assert_eq!(preview["steps"][1]["needs_confirmation"], true);
        let confirmation = preview["confirmation"]["confirmation_id"].clone();
        assert!(confirmation.is_string());
        // A preview sends nothing.
        assert!(fake.calls.lock().unwrap().is_empty());
        assert!(state
            .ledger
            .lock()
            .await
            .recent("pilot-home", 5)
            .unwrap()
            .is_empty());

        let (status, _) = call(
            state.clone(),
            "POST",
            "/v1/plans/run",
            Some(&owner),
            Some(run.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        // A confirmation is for this exact plan: an edited one is refused.
        let mut edited: Value = serde_json::from_str(&run).unwrap();
        edited["plan"]["steps"][0]["value"] = Value::Bool(true);
        let edited = edited.to_string();
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/plans/run",
                Some(&owner),
                Some(with_confirmation(&edited, &confirmation))
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
        let (status, receipt) = call(
            state.clone(),
            "POST",
            "/v1/plans/run",
            Some(&owner),
            Some(with_confirmation(&run, &confirmation)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(receipt["state"], "completed");
        assert_eq!(fake.calls.lock().unwrap().len(), 2);
        // One confirmation, one run.
        let again = two_step_plan("run:sensitive-again", "stop");
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/plans/run",
                Some(&owner),
                Some(with_confirmation(&again, &confirmation))
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
        assert_eq!(fake.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_step_marked_for_confirmation_and_a_blocked_preview() {
        let (state, fake) = plan_state(&[("light.living", true), ("light.other", true)]).await;
        let owner = "o".repeat(32);
        let run = two_step_plan("run:marked", "stop").replacen(
            r#""requires_confirmation":false"#,
            r#""requires_confirmation":true"#,
            1,
        );
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/plans/run",
                Some(&owner),
                Some(run.clone())
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let (_, preview) = call(
            state.clone(),
            "POST",
            "/v1/plans/preview",
            Some(&owner),
            Some(preview_of(&run)),
        )
        .await;
        assert_eq!(preview["verdict"], "needs_confirmation");
        assert_eq!(preview["steps"][0]["needs_confirmation"], true);
        assert_eq!(preview["steps"][1]["needs_confirmation"], false);
        let (status, receipt) = call(
            state.clone(),
            "POST",
            "/v1/plans/run",
            Some(&owner),
            Some(with_confirmation(
                &run,
                &preview["confirmation"]["confirmation_id"],
            )),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(receipt["state"], "completed");

        // The member is not the plan's actor: blocked, with the reason, and no
        // confirmation is handed out.
        let (status, blocked) = call(
            state,
            "POST",
            "/v1/plans/preview",
            Some(&"m".repeat(32)),
            Some(preview_of(&two_step_plan("run:other", "stop"))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(blocked["verdict"], "blocked");
        assert_eq!(blocked["reason"], "actor");
        assert!(blocked["confirmation"].is_null());
        assert_eq!(fake.calls.lock().unwrap().len(), 2);
    }

    fn approved_plan(at: &str, revision: u64, value: bool) -> String {
        serde_json::json!({
            "schema_version":"1.0", "kind":"rule_plan", "household_id":"pilot-home",
            "plan_id":"plan:night", "revision":revision,
            "actor":{"actor_type":"user","actor_id":"pilot-owner"},
            "trigger":{"type":"at","at":at}, "conditions":[],
            "steps":[
                {"step_id":"step:light","device_id":"ha:light.living","capability_id":"power",
                 "operation":"set","value":value,"depends_on":[],"required_role":"owner",
                 "requires_confirmation":false,"on_failure":"stop"}
            ]
        })
        .to_string()
    }

    #[tokio::test]
    async fn an_approved_trigger_runs_its_exact_revision_once() {
        let (state, fake) = plan_state(&[("light.living", true), ("light.other", true)]).await;
        let owner = "o".repeat(32);
        let now = Utc::now();
        let at =
            (now - chrono::Duration::minutes(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let plan = approved_plan(&at, 1, false);
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/plans/approve",
                Some(&"m".repeat(32)),
                Some(plan.clone())
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/plans/approve",
                Some(&owner),
                Some(plan.clone())
            )
            .await
            .0,
            StatusCode::CREATED
        );
        // Approving again is harmless; changing an approved revision is not.
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/plans/approve",
                Some(&owner),
                Some(plan)
            )
            .await
            .0,
            StatusCode::CREATED
        );
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/plans/approve",
                Some(&owner),
                Some(approved_plan(&at, 1, true))
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
        let manual = approved_plan(&at, 2, false).replace(
            &format!("{{\"at\":\"{at}\",\"type\":\"at\"}}"),
            "{\"type\":\"manual\"}",
        );
        assert!(manual.contains("manual"));
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/plans/approve",
                Some(&owner),
                Some(manual)
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );

        {
            let ledger = state.ledger.lock().await;
            assert_eq!(
                rule_trigger::due(&ledger, "pilot-home", now).unwrap().len(),
                1
            );
        }
        assert_eq!(execute_rule_fires(&state, now).await.unwrap(), 1);
        assert_eq!(execute_rule_fires(&state, now).await.unwrap(), 0);
        assert_eq!(
            *fake.calls.lock().unwrap(),
            [("light.living".to_owned(), false)]
        );
        let fire = {
            let ledger = state.ledger.lock().await;
            rule_trigger::recent_fires(&ledger, "pilot-home")
                .unwrap()
                .remove(0)
        };
        let run_id = plan_run::run_id_for_fire("plan:night", 1, &fire.occurrence_key);
        let (_, run) = call(
            state.clone(),
            "GET",
            &format!("/v1/plans/runs/{run_id}"),
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(run["state"], "completed");
        assert_eq!(run["revision"], 1);
        let commands = state.ledger.lock().await.recent("pilot-home", 10).unwrap();
        assert_eq!(commands[0].request.actor.actor_type, ActorType::Automation);
        assert_eq!(commands[0].request.actor.actor_id, run_id);
    }

    #[tokio::test]
    async fn a_fire_reserved_before_a_restart_is_never_run_again() {
        let (state, fake) = plan_state(&[("light.living", true), ("light.other", true)]).await;
        let owner = "o".repeat(32);
        let now = Utc::now();
        let at =
            (now - chrono::Duration::minutes(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let plan = approved_plan(&at, 1, false);
        call(
            state.clone(),
            "POST",
            "/v1/plans/approve",
            Some(&owner),
            Some(plan.clone()),
        )
        .await;
        {
            let ledger = state.ledger.lock().await;
            let fire = rule_trigger::due(&ledger, "pilot-home", now)
                .unwrap()
                .remove(0);
            // The unit stopped after reserving the run, before recording the fire.
            let run_id = plan_run::run_id_for_fire("plan:night", 1, &fire.occurrence_key);
            let plan: Plan = serde_json::from_str(&plan).unwrap();
            plan_run::start(&ledger, &run_id, &plan).unwrap();
            assert_eq!(plan_run::adopt_interrupted(&ledger).unwrap(), 1);
        }
        assert_eq!(execute_rule_fires(&state, now).await.unwrap(), 1);
        assert_eq!(execute_rule_fires(&state, now).await.unwrap(), 0);
        assert!(fake.calls.lock().unwrap().is_empty());
        let (_, alerts) = call(state, "GET", "/v1/alerts", Some(&owner), None).await;
        assert_eq!(alerts["critical"][0]["reason_code"], "interrupted");
    }

    #[tokio::test]
    async fn late_or_unapproved_fires_are_recorded_and_not_run() {
        let (state, fake) = plan_state(&[("light.living", true), ("light.other", true)]).await;
        let owner = "o".repeat(32);
        let now = Utc::now();
        let late =
            (now - chrono::Duration::hours(2)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        call(
            state.clone(),
            "POST",
            "/v1/plans/approve",
            Some(&owner),
            Some(approved_plan(&late, 1, false)),
        )
        .await;
        let bare = serde_json::json!({
            "household_id": "pilot-home", "plan_id": "plan:bare", "revision": 1,
            "trigger": {"type": "at", "at": (now - chrono::Duration::minutes(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)}
        })
        .to_string();
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/rule-triggers",
                Some(&owner),
                Some(bare)
            )
            .await
            .0,
            StatusCode::CREATED
        );
        let fires = {
            let ledger = state.ledger.lock().await;
            rule_trigger::due(&ledger, "pilot-home", now).unwrap()
        };
        assert_eq!(fires.len(), 2);
        assert_eq!(execute_rule_fires(&state, now).await.unwrap(), 2);
        assert!(fake.calls.lock().unwrap().is_empty());
        let ledger = state.ledger.lock().await;
        let mut outcomes: Vec<String> = fires
            .iter()
            .map(|fire| plan_run::fire_outcome(&ledger, fire).unwrap().unwrap().0)
            .collect();
        outcomes.sort();
        assert_eq!(outcomes, ["skipped:missed_window", "skipped:not_approved"]);
    }

    #[tokio::test]
    async fn owner_registers_time_trigger_without_sending_a_device_command() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        let owner = "o".repeat(32);
        let input = serde_json::json!({
            "household_id": "pilot-home",
            "plan_id": "plan:night",
            "revision": 1,
            "trigger": {"type": "at", "at": "2026-12-03T20:00:00Z"}
        })
        .to_string();
        let (forbidden, _) = call(
            state.clone(),
            "POST",
            "/v1/rule-triggers",
            Some(&"r".repeat(32)),
            Some(input.clone()),
        )
        .await;
        assert_eq!(forbidden, StatusCode::FORBIDDEN);
        let (created, _) = call(
            state.clone(),
            "POST",
            "/v1/rule-triggers",
            Some(&owner),
            Some(input),
        )
        .await;
        assert_eq!(created, StatusCode::CREATED);
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-03T20:01:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let ledger = state.ledger.lock().await;
        assert_eq!(
            rule_trigger::due(&ledger, "pilot-home", now.clone())
                .unwrap()
                .len(),
            1
        );
        assert!(rule_trigger::due(&ledger, "pilot-home", now)
            .unwrap()
            .is_empty());
        assert!(ledger.recent("pilot-home", 10).unwrap().is_empty());
        drop(ledger);
        let (status, fires) = call(state, "GET", "/v1/rule-fires", Some(&owner), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fires.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn state_trigger_requires_a_known_device_and_owner() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        let input = serde_json::json!({
            "household_id": "pilot-home",
            "plan_id": "plan:light",
            "revision": 1,
            "trigger": {"type": "device_state", "device_id": "ha:light.living", "capability_id": "power", "value": true}
        }).to_string();
        let (unknown, _) = call(
            state.clone(),
            "POST",
            "/v1/rule-triggers",
            Some(&"o".repeat(32)),
            Some(input.clone()),
        )
        .await;
        assert_eq!(unknown, StatusCode::UNPROCESSABLE_ENTITY);
        state.inventory = Inventory::with(vec![pilot_light("ha:light.living", "Svetlo")]);
        let (forbidden, _) = call(
            state.clone(),
            "POST",
            "/v1/rule-triggers",
            Some(&"r".repeat(32)),
            Some(input.clone()),
        )
        .await;
        assert_eq!(forbidden, StatusCode::FORBIDDEN);
        let (created, _) = call(
            state,
            "POST",
            "/v1/rule-triggers",
            Some(&"o".repeat(32)),
            Some(input),
        )
        .await;
        assert_eq!(created, StatusCode::CREATED);
    }

    #[tokio::test]
    async fn guest_scope_is_device_bound_and_revocation_blocks_a_new_command() {
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.inventory = Inventory::with(vec![
            pilot_light("ha:light.one", "One"),
            pilot_light("ha:light.two", "Two"),
        ]);
        state.ha_config = Some(HaConfig {
            websocket_url: "ws://127.0.0.1:1/api/websocket".into(),
            token: "unused".into(),
        });
        let issued = {
            let mut ledger = state.ledger.lock().await;
            let pairing = identity::start_pairing(
                &mut ledger,
                "pilot-home",
                Role::Guest,
                "guest:one",
                "pilot-owner",
                Utc::now(),
            )
            .unwrap();
            identity::redeem(&mut ledger, "pilot-home", &pairing.code, Utc::now())
                .unwrap()
                .unwrap()
        };
        let scope_path = format!("/v1/guest/grants/{}/ha:light.one", issued.credential_id);
        let expiry = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        let (granted, _) = call(state.clone(), "PUT", &scope_path, Some(&"o".repeat(32)),
            Some(serde_json::json!({"capability_id":"power","expires_at":expiry.replace("+00:00", "Z")}).to_string())).await;
        assert_eq!(granted, StatusCode::NO_CONTENT);
        let command = |device: &str, key: &str| {
            serde_json::json!({
                "household_id":"pilot-home", "device_id":device, "value":false,
                "idempotency_key":key, "correlation_id":key
            })
            .to_string()
        };
        let (other, _) = call(
            state.clone(),
            "POST",
            "/v1/guest/commands",
            Some(&issued.token),
            Some(command("ha:light.two", "guest:other")),
        )
        .await;
        assert_eq!(other, StatusCode::FORBIDDEN);
        let (allowed, snapshot) = call(
            state.clone(),
            "POST",
            "/v1/guest/commands",
            Some(&issued.token),
            Some(command("ha:light.one", "guest:first")),
        )
        .await;
        assert_eq!(allowed, StatusCode::OK);
        assert_eq!(snapshot["status"], "failed");
        let (revoked, _) = call(
            state.clone(),
            "DELETE",
            &scope_path,
            Some(&"o".repeat(32)),
            None,
        )
        .await;
        assert_eq!(revoked, StatusCode::NO_CONTENT);
        let (blocked, _) = call(
            state.clone(),
            "POST",
            "/v1/guest/commands",
            Some(&issued.token),
            Some(command("ha:light.one", "guest:second")),
        )
        .await;
        assert_eq!(blocked, StatusCode::FORBIDDEN);
        assert_eq!(
            state
                .ledger
                .lock()
                .await
                .recent("pilot-home", 10)
                .unwrap()
                .len(),
            1
        );
        let (audit_status, audit) = call(
            state.clone(),
            "GET",
            "/v1/guest/audit",
            Some(&"o".repeat(32)),
            None,
        )
        .await;
        assert_eq!(audit_status, StatusCode::OK);
        assert!(audit
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["reason"] == "scope_revoked"));
        let credential_path = format!("/v1/credentials/{}", issued.credential_id);
        let (revoked_token, _) = call(
            state.clone(),
            "DELETE",
            &credential_path,
            Some(&"o".repeat(32)),
            None,
        )
        .await;
        assert_eq!(revoked_token, StatusCode::NO_CONTENT);
        let (unauthorized, _) = call(
            state,
            "POST",
            "/v1/guest/commands",
            Some(&issued.token),
            Some(command("ha:light.one", "guest:third")),
        )
        .await;
        assert_eq!(unauthorized, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn pairing_and_revocation_walk_the_whole_way() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        state.member_token = Some("m".repeat(32));
        let owner = "o".repeat(32);
        let wanted = serde_json::json!({
            "household_id": "pilot-home",
            "role": "member",
            "actor_id": "lukas"
        })
        .to_string();

        // Párovať smie iba vlastník.
        for token in [None, Some("m".repeat(32)), Some("r".repeat(32))] {
            let expected = if token.is_none() {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::FORBIDDEN
            };
            let status = call(
                state.clone(),
                "POST",
                "/v1/pairings",
                token.as_deref(),
                Some(wanted.clone()),
            )
            .await
            .0;
            assert_eq!(status, expected);
        }

        let (status, pairing) = call(
            state.clone(),
            "POST",
            "/v1/pairings",
            Some(&owner),
            Some(wanted),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let code = pairing["code"].as_str().unwrap().to_owned();
        assert_eq!(pairing["role"], "member");
        assert_eq!(pairing["actor_id"], "lukas");

        // Kód tejto domácnosti nevydá prístup k inej.
        let foreign =
            serde_json::json!({"household_id": "other-home", "code": code.clone()}).to_string();
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/pairings/redeem",
                None,
                Some(foreign)
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );

        let redeem = serde_json::json!({"household_id": "pilot-home", "code": code}).to_string();
        let (status, issued) = call(
            state.clone(),
            "POST",
            "/v1/pairings/redeem",
            None,
            Some(redeem.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let token = issued["token"].as_str().unwrap().to_owned();
        let credential_id = issued["credential_id"].as_str().unwrap().to_owned();

        // Jednorazový kód sa druhýkrát vymeniť nedá.
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/pairings/redeem",
                None,
                Some(redeem)
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );

        // Vydaný token funguje a nesie svojho aktéra, nie zástupné meno roly.
        let (status, me) = call(state.clone(), "GET", "/v1/me", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(me["role"], "member");
        assert_eq!(me["actor_id"], "lukas");
        assert_eq!(me["household_id"], "pilot-home");
        assert_eq!(me["credential_id"], credential_id);
        assert_eq!(me["can_control_devices"], true);

        // Vydaná kreditíva neovláda inú domácnosť, aj keď rolu na to má.
        let elsewhere = serde_json::json!({
            "household_id": "other-home",
            "device_id": "ha:light.living",
            "value": true,
            "idempotency_key": "idem-cross",
            "correlation_id": "corr-cross"
        })
        .to_string();
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/commands",
                Some(&token),
                Some(elsewhere)
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );

        // Prehľad kreditív patrí vlastníkovi a token v ňom nie je.
        assert_eq!(
            call(state.clone(), "GET", "/v1/credentials", Some(&token), None)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        let (status, listed) =
            call(state.clone(), "GET", "/v1/credentials", Some(&owner), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed[0]["credential_id"], credential_id);
        assert_eq!(listed[0]["actor_id"], "lukas");
        assert!(!serde_json::to_string(&listed).unwrap().contains(&token));

        // Odobrať smie vlastník, a potom je ten token 401.
        let path = format!("/v1/credentials/{credential_id}");
        assert_eq!(
            call(state.clone(), "DELETE", &path, Some(&token), None)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(state.clone(), "DELETE", &path, Some(&owner), None)
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            call(state.clone(), "GET", "/v1/me", Some(&token), None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(state, "DELETE", &path, Some(&owner), None).await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn a_backup_is_owner_only_and_lands_as_an_openable_database() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        let owner = "o".repeat(32);

        assert_eq!(
            call(state.clone(), "POST", "/v1/backup", None, None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/backup",
                Some(&"r".repeat(32)),
                None
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        // Bez nastaveného priečinka nie je kam zálohovať.
        assert_eq!(
            call(state.clone(), "POST", "/v1/backup", Some(&owner), None)
                .await
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );

        let directory =
            std::env::temp_dir().join(format!("genesis-api-backup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        state.backup_dir = Some(Arc::new(directory.clone()));
        let (status, written) = call(state, "POST", "/v1/backup", Some(&owner), None).await;
        assert_eq!(status, StatusCode::CREATED);
        assert!(written["bytes"].as_u64().unwrap() > 0);
        // Záloha nie je len súbor — je to databáza, ktorú sa dá otvoriť.
        assert!(Ledger::open(written["path"].as_str().unwrap()).is_ok());
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// ELYSIUM-497: spotrebu vidí iba vlastník a senzor sa priradí zariadeniu,
    /// ktoré meria; citlivé zariadenie je označené.
    #[tokio::test]
    async fn the_energy_overview_is_owner_only_and_joins_sensors_to_devices() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        state.member_token = Some("m".repeat(32));
        state.sensitive_devices = Arc::new(vec!["ha:switch.boiler".to_owned()]);
        state.inventory = Inventory::with_energy(
            vec![pilot_light("ha:switch.boiler", "Bojler")],
            vec![ha::EnergyReading {
                sensor_id: "ha:sensor.boiler_power".to_owned(),
                name: "Bojler výkon".to_owned(),
                kind: ha::EnergyKind::Power,
                value: Some(2000.0),
                cumulative: false,
                observed_at: None,
                availability: ha::Availability::Online,
            }],
        );
        let mut rooms = RegistrySnapshot::default();
        rooms
            .hardware_ref_of_device
            .insert("ha:switch.boiler".to_owned(), "ha:hw-boiler".to_owned());
        rooms.hardware_ref_of_sensor.insert(
            "ha:sensor.boiler_power".to_owned(),
            "ha:hw-boiler".to_owned(),
        );
        state.ha_registry = Registry::with(rooms);

        assert_eq!(
            call(state.clone(), "GET", "/v1/energy", None, None).await.0,
            StatusCode::UNAUTHORIZED
        );
        for token in ["m".repeat(32), "r".repeat(32)] {
            assert_eq!(
                call(state.clone(), "GET", "/v1/energy", Some(&token), None)
                    .await
                    .0,
                StatusCode::FORBIDDEN
            );
        }
        let owner = "o".repeat(32);
        let (status, body) = call(state, "GET", "/v1/energy", Some(&owner), None).await;
        assert_eq!(status, StatusCode::OK);
        let boiler = &body["devices"][0];
        assert_eq!(boiler["device_id"], "ha:switch.boiler");
        assert_eq!(boiler["safety_critical"], true);
        assert_eq!(boiler["sensors"][0]["sensor"]["value"], 2000.0);
        // Bez vzoriek žiadne číslo, iba priznaná nulová pokrytosť.
        assert_eq!(boiler["sensors"][0]["last_24h"]["kwh"], Value::Null);
        assert_eq!(boiler["sensors"][0]["last_24h"]["coverage"], 0.0);
        assert_eq!(body["retention_days"], energy::RETENTION_DAYS);
        assert!(body["unassigned"].as_array().unwrap().is_empty());
    }

    /// ELYSIUM-497: tarifu a náhľad plánu má iba vlastník; chyby majú kód,
    /// podľa ktorého panel povie, čo chýba.
    #[tokio::test]
    async fn the_energy_tariff_and_plan_preview_are_owner_only_and_explain_refusals() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        state.member_token = Some("m".repeat(32));
        state.sensitive_devices = Arc::new(vec!["ha:switch.boiler".to_owned()]);
        state.inventory = Inventory::with(vec![pilot_light("ha:switch.boiler", "Bojler")]);
        let owner = "o".repeat(32);
        let member = "m".repeat(32);
        let tariff = serde_json::json!({
            "currency": "EUR",
            "periods": [
                {"name": "nízka", "price_per_kwh": 0.1, "days": [1,2,3,4,5,6,7], "from": "22:00", "to": "06:00"},
                {"name": "vysoká", "price_per_kwh": 0.2, "days": [1,2,3,4,5,6,7], "from": "06:00", "to": "22:00"}
            ]
        });
        let plan = serde_json::json!({"devices": [{"device_id": "ha:switch.boiler", "run_hours_per_day": 3}]});

        for (method, path, body) in [
            ("GET", "/v1/energy/tariff", None),
            ("PUT", "/v1/energy/tariff", Some(tariff.to_string())),
            ("POST", "/v1/energy/plan/preview", Some(plan.to_string())),
        ] {
            let (status, _) = call(state.clone(), method, path, Some(&member), body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        }

        let (status, body) = call(
            state.clone(),
            "GET",
            "/v1/energy/tariff",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "energy_tariff_missing");
        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/energy/plan/preview",
            Some(&owner),
            Some(plan.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "energy_tariff_missing");

        let mut overlapping = tariff.clone();
        overlapping["periods"][1]["from"] = "05:00".into();
        let (status, body) = call(
            state.clone(),
            "PUT",
            "/v1/energy/tariff",
            Some(&owner),
            Some(overlapping.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"], "invalid_tariff");

        let (status, body) = call(
            state.clone(),
            "PUT",
            "/v1/energy/tariff",
            Some(&owner),
            Some(tariff.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["priced_hours"], 168);
        assert_eq!(body["complete"], true);

        // Časové pásmo HA ešte nie je známe, takže hodiny tarify sa nedajú čítať.
        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/energy/plan/preview",
            Some(&owner),
            Some(plan.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "time_zone_unknown");

        state.ha_registry = Registry::with(RegistrySnapshot {
            time_zone: Some("Europe/Bratislava".to_owned()),
            ..Default::default()
        });
        let (status, body) = call(
            state,
            "POST",
            "/v1/energy/plan/preview",
            Some(&owner),
            Some(plan.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["preview"], true);
        assert_eq!(body["time_zone"], "Europe/Bratislava");
        assert_eq!(body["devices"][0]["status"], "excluded");
        assert_eq!(body["devices"][0]["reason"], "safety_critical");
    }

    /// ELYSIUM-497: schválený plán prepne zariadenie raz pri každom prechode
    /// cez auditovanú cestu povelov a citlivé zariadenie overí pri každom znova.
    #[tokio::test]
    async fn an_approved_energy_plan_switches_the_device_once_per_transition() {
        let (mut state, fake) = plan_state(&[("light.living", false)]).await;
        state.inventory = Inventory::with_energy(
            vec![pilot_light("ha:light.living", "Bojler")],
            vec![ha::EnergyReading {
                sensor_id: "ha:sensor.living_power".to_owned(),
                name: "Bojler výkon".to_owned(),
                kind: ha::EnergyKind::Power,
                value: Some(0.0),
                cumulative: false,
                observed_at: None,
                availability: ha::Availability::Online,
            }],
        );
        let mut rooms = RegistrySnapshot {
            time_zone: Some("UTC".to_owned()),
            ..Default::default()
        };
        rooms
            .hardware_ref_of_device
            .insert("ha:light.living".to_owned(), "ha:hw-boiler".to_owned());
        rooms.hardware_ref_of_sensor.insert(
            "ha:sensor.living_power".to_owned(),
            "ha:hw-boiler".to_owned(),
        );
        state.ha_registry = Registry::with(rooms);
        let owner = "o".repeat(32);
        let member = "m".repeat(32);
        let plan = serde_json::json!({
            "devices": [{"device_id": "ha:light.living", "run_hours_per_day": 2}]
        })
        .to_string();

        assert_eq!(
            call(state.clone(), "GET", "/v1/energy/plan", Some(&member), None)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        let (status, body) =
            call(state.clone(), "GET", "/v1/energy/plan", Some(&owner), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "energy_plan_missing");
        let (status, body) = call(
            state.clone(),
            "PUT",
            "/v1/energy/plan",
            Some(&owner),
            Some(plan.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "energy_tariff_missing");

        let now = Utc::now();
        {
            let ledger = state.ledger.lock().await;
            let flat = energy_plan::Tariff {
                currency: "EUR".to_owned(),
                periods: vec![energy_plan::Period {
                    name: "jednotná".to_owned(),
                    price_per_kwh: 0.15,
                    days: (1..=7).collect(),
                    from: "00:00".to_owned(),
                    to: "00:00".to_owned(),
                }],
            };
            energy_plan::store(
                &ledger,
                "pilot-home",
                flat,
                "owner",
                now - chrono::Duration::days(8),
            )
            .unwrap();
            let mut t = now - chrono::Duration::days(2);
            while t <= now {
                energy::record(
                    &ledger,
                    &[ha::EnergyReading {
                        sensor_id: "ha:sensor.living_power".to_owned(),
                        name: "Bojler výkon".to_owned(),
                        kind: ha::EnergyKind::Power,
                        value: Some(100.0),
                        cumulative: false,
                        observed_at: None,
                        availability: ha::Availability::Online,
                    }],
                    t,
                )
                .unwrap();
                t += chrono::Duration::minutes(5);
            }
        }
        let (status, view) = call(
            state.clone(),
            "PUT",
            "/v1/energy/plan",
            Some(&owner),
            Some(plan),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view}");
        let plan_id = view["plan_id"].as_str().unwrap().to_owned();
        assert_eq!(view["approved_preview"]["preview"], true);
        assert_eq!(view["time_zone"], "UTC");
        // Jednotná cena: zajtra beží prvé dve hodiny dňa.
        let tomorrow = &view["schedule"][1];
        assert_eq!(tomorrow["runs"].as_array().unwrap().len(), 1);
        let on_at: DateTime<Utc> = tomorrow["runs"][0]["power_on_at"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let off_at: DateTime<Utc> = tomorrow["runs"][0]["power_off_at"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(off_at - on_at, chrono::Duration::hours(2));

        let minute = chrono::Duration::minutes(1);
        assert_eq!(run_energy_plan(&state, on_at + minute).await.unwrap(), 1);
        assert_eq!(
            run_energy_plan(&state, on_at + minute * 2).await.unwrap(),
            0
        );
        assert_eq!(
            *fake.calls.lock().unwrap(),
            [("light.living".to_owned(), true)]
        );
        // Vlastník zariadenie medzitým označil za citlivé: vypnutie sa nevykoná.
        let mut sensitive = state.clone();
        sensitive.sensitive_devices = Arc::new(vec!["ha:light.living".to_owned()]);
        assert_eq!(
            run_energy_plan(&sensitive, off_at + minute).await.unwrap(),
            1
        );
        assert_eq!(fake.calls.lock().unwrap().len(), 1);

        let (_, view) = call(state.clone(), "GET", "/v1/energy/plan", Some(&owner), None).await;
        let actions = view["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0]["power"], false);
        assert_eq!(actions[0]["outcome"], "skipped");
        assert_eq!(actions[0]["reason"], "safety_critical");
        assert_eq!(actions[1]["power"], true);
        assert_eq!(actions[1]["outcome"], "sent");
        assert!(matches!(
            actions[1]["command_status"].as_str(),
            Some("provider_confirmed" | "device_confirmed")
        ));
        let commands = state.ledger.lock().await.recent("pilot-home", 10).unwrap();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].request.actor.actor_type, ActorType::Automation);
        assert_eq!(commands[0].request.actor.actor_id, plan_id);
        assert_eq!(view["evaluation"][0]["confidence"], "none");

        let (status, body) = call(
            state.clone(),
            "DELETE",
            "/v1/energy/plan",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["plan_id"], plan_id.as_str());
        // Zastavený plán už nič neprepne.
        assert_eq!(
            run_energy_plan(&state, on_at + chrono::Duration::days(1) + minute)
                .await
                .unwrap(),
            0
        );
        let (status, body) = call(state, "DELETE", "/v1/energy/plan", Some(&owner), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "energy_plan_missing");
    }

    /// ELYSIUM-481: náhľad migrácie vidí iba vlastník, číta automatizácie z HA
    /// a nič nevykoná ani nezapíše.
    #[tokio::test]
    async fn the_ha_migration_preview_reads_automations_and_changes_nothing() {
        let unconfigured = {
            let mut state = test_state(None);
            state.write_token = Some("o".repeat(32));
            state
        };
        let owner = "o".repeat(32);
        let (status, body) = call(
            unconfigured,
            "GET",
            "/v1/migration/ha/preview",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "ha_not_configured");

        let (state, fake) = plan_state(&[
            ("light.living", true),
            ("light.other", false),
            ("automation.lights_off", true),
            ("automation.unreadable", false),
        ])
        .await;
        fake.automations.lock().unwrap().insert(
            "automation.lights_off".to_owned(),
            serde_json::json!({
                "triggers": [{"trigger": "state", "entity_id": "light.living", "to": "off"}],
                "actions": [{"action": "light.turn_off", "target": {"entity_id": "light.other"}}]
            }),
        );
        assert_eq!(
            call(
                state.clone(),
                "GET",
                "/v1/migration/ha/preview",
                Some(&"m".repeat(32)),
                None
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        let ledger_before = state
            .ledger
            .lock()
            .await
            .recent("pilot-home", 10)
            .unwrap()
            .len();
        let (status, body) = call(
            state.clone(),
            "GET",
            "/v1/migration/ha/preview",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["preview"], true);
        assert_eq!(body["summary"]["automations"], 2);
        assert_eq!(body["summary"]["controllable_entities"], 2);
        let automations = body["automations"].as_array().unwrap();
        assert_eq!(automations[0]["entity_id"], "automation.lights_off");
        assert_eq!(automations[0]["status"], "importable");
        assert_eq!(automations[0]["enabled"], true);
        assert_eq!(
            automations[0]["rule"]["steps"][0]["device_id"],
            "ha:light.other"
        );
        assert_eq!(automations[1]["status"], "config_unavailable");
        assert_eq!(automations[1]["enabled"], false);
        // Náhľad nič neposlal do HA ani nezapísal do ledgeru.
        assert!(fake.calls.lock().unwrap().is_empty());
        assert_eq!(
            state
                .ledger
                .lock()
                .await
                .recent("pilot-home", 10)
                .unwrap()
                .len(),
            ledger_before
        );
        assert!(fake.power("light.living"));
    }

    async fn migration_state() -> (AppState, FakeHa) {
        let (state, fake) = plan_state(&[
            ("light.living", true),
            ("light.other", false),
            ("automation.lights_off", true),
        ])
        .await;
        fake.automations.lock().unwrap().insert(
            "automation.lights_off".to_owned(),
            serde_json::json!({
                "triggers": [{"trigger": "state", "entity_id": "light.living", "to": "off"}],
                "actions": [{"action": "light.turn_off", "target": {"entity_id": "light.other"}}]
            }),
        );
        (state, fake)
    }

    async fn migration_fingerprint(state: &AppState) -> String {
        let (_, preview) = call(
            state.clone(),
            "GET",
            "/v1/migration/ha/preview",
            Some(&"o".repeat(32)),
            None,
        )
        .await;
        preview["automations"][0]["fingerprint"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// ELYSIUM-481: presun prebehne iba s odtlačkom z náhľadu. Genesis
    /// pravidlo schváli a HA automatizáciu vypne; návrat to obráti a
    /// schválené pravidlo ostane.
    #[tokio::test]
    async fn a_confirmed_move_hands_the_automation_to_genesis_and_return_gives_it_back() {
        let (state, fake) = migration_state().await;
        let owner = "o".repeat(32);
        let move_body = |fingerprint: &str| {
            serde_json::json!({"automations": [
                {"entity_id": "automation.lights_off", "fingerprint": fingerprint}
            ]})
            .to_string()
        };
        let active = |state: &AppState| {
            let state = state.clone();
            async move {
                rule_trigger::active_rules(&*state.ledger.lock().await, "pilot-home")
                    .unwrap()
                    .into_iter()
                    .map(|rule| (rule.plan_id, rule.revision))
                    .collect::<Vec<_>>()
            }
        };

        // Bez odtlačku z náhľadu sa nezmení nič.
        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/migration/ha/move",
            Some(&owner),
            Some(move_body("0000")),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "migration_not_confirmable");
        assert_eq!(body["automations"][0]["reason"], "changed_since_preview");
        assert!(fake.calls.lock().unwrap().is_empty());
        assert!(active(&state).await.is_empty());
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/migration/ha/move",
                Some(&"m".repeat(32)),
                Some(move_body("0000"))
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );

        let fingerprint = migration_fingerprint(&state).await;
        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/migration/ha/move",
            Some(&owner),
            Some(move_body(&fingerprint)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["automations"][0]["state"], "moved");
        assert_eq!(
            body["automations"][0]["plan_id"],
            "ha:automation.lights_off"
        );
        assert_eq!(
            *fake.calls.lock().unwrap(),
            [("automation.lights_off".to_owned(), false)]
        );
        assert!(!fake.power("automation.lights_off"));
        assert_eq!(
            active(&state).await,
            [("ha:automation.lights_off".to_owned(), 1)]
        );

        // Presunutá automatizácia sa nepresunie druhýkrát a náhľad ju ukáže
        // ako duplicitu pravidla, ktoré ju nahradilo.
        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/migration/ha/move",
            Some(&owner),
            Some(move_body(&fingerprint)),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["automations"][0]["reason"], "already_moved");
        let (_, preview) = call(
            state.clone(),
            "GET",
            "/v1/migration/ha/preview",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(preview["automations"][0]["status"], "duplicate");
        assert_eq!(
            preview["automations"][0]["duplicate_of"],
            "ha:automation.lights_off"
        );

        let return_body = serde_json::json!({"entity_ids": ["automation.lights_off"]}).to_string();
        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/migration/ha/return",
            Some(&owner),
            Some(return_body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["automations"][0]["state"], "returned");
        assert!(fake.power("automation.lights_off"));
        assert!(active(&state).await.is_empty());
        // Schválené pravidlo ostalo v histórii.
        assert!(plan_run::approved(
            &*state.ledger.lock().await,
            "pilot-home",
            "ha:automation.lights_off",
            1
        )
        .unwrap()
        .is_some());
        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/migration/ha/return",
            Some(&owner),
            Some(return_body),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["automations"][0]["reason"], "not_moved");

        // Ten istý obsah sa znova presunie s tou istou revíziou.
        let fingerprint = migration_fingerprint(&state).await;
        let (_, body) = call(
            state.clone(),
            "POST",
            "/v1/migration/ha/move",
            Some(&owner),
            Some(move_body(&fingerprint)),
        )
        .await;
        assert_eq!(body["automations"][0]["revision"], 1);
        let (_, history) = call(
            state.clone(),
            "GET",
            "/v1/migration/ha/moves",
            Some(&owner),
            None,
        )
        .await;
        let states: Vec<_> = history
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["state"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(states, ["moved", "returned"]);
    }

    /// Keď HA vypnutie odmietne, pravidlo v Genesis sa hneď zruší a
    /// automatizácia ostane v HA, takže nebežia dve kópie.
    #[tokio::test]
    async fn a_move_that_home_assistant_refuses_leaves_everything_in_home_assistant() {
        let (state, fake) = migration_state().await;
        let fingerprint = migration_fingerprint(&state).await;
        fake.script.lock().unwrap().push_back(FakeCall::Reject);
        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/migration/ha/move",
            Some(&"o".repeat(32)),
            Some(
                serde_json::json!({"automations": [
                    {"entity_id": "automation.lights_off", "fingerprint": fingerprint}
                ]})
                .to_string(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["automations"][0]["state"], "move_failed");
        assert_eq!(body["automations"][0]["reason"], "ha_refused");
        assert!(fake.power("automation.lights_off"));
        assert!(
            rule_trigger::active_rules(&*state.ledger.lock().await, "pilot-home")
                .unwrap()
                .is_empty()
        );
        let ledger = state.ledger.lock().await;
        assert_eq!(
            ha_migration::active_move(&ledger, "pilot-home", "automation.lights_off").unwrap(),
            None
        );
    }

    /// Najmenšie falošné zariadenie Shelly Gen2: odpovedá na RPC párovania,
    /// stavu a povelu cez WebSocket. Vráti adresu a zoznam prijatých
    /// `Switch.Set`.
    async fn fake_shelly(id: &'static str) -> (String, Arc<std::sync::Mutex<Vec<bool>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let sets: Arc<std::sync::Mutex<Vec<bool>>> = Arc::default();
        let output = Arc::new(std::sync::Mutex::new((false, "init")));
        let recorded = Arc::clone(&sets);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let sets = Arc::clone(&recorded);
                let output = Arc::clone(&output);
                tokio::spawn(async move {
                    let mut socket = accept_async(stream).await.unwrap();
                    while let Some(Ok(frame)) = socket.next().await {
                        let Ok(request) =
                            serde_json::from_str::<Value>(frame.to_text().unwrap_or(""))
                        else {
                            continue;
                        };
                        let switch = |output: &std::sync::Mutex<(bool, &str)>| {
                            let (on, source) = *output.lock().unwrap();
                            serde_json::json!({"id": 0, "output": on, "source": source})
                        };
                        let result = match request["method"].as_str() {
                            Some("Shelly.GetDeviceInfo") => serde_json::json!({
                                "id": id, "gen": 2, "model": "SNSW-001P16EU", "app": "Plus1PM",
                                "ver": "1.0.8", "auth_en": false, "name": "Bojler"
                            }),
                            Some("Shelly.GetStatus") => {
                                serde_json::json!({"switch:0": switch(&output)})
                            }
                            Some("Switch.GetStatus") => switch(&output),
                            Some("Switch.Set") => {
                                let on = request["params"]["on"].as_bool().unwrap();
                                sets.lock().unwrap().push(on);
                                let was_on = output.lock().unwrap().0;
                                *output.lock().unwrap() = (on, "WS_in");
                                serde_json::json!({"was_on": was_on})
                            }
                            _ => continue,
                        };
                        let reply =
                            serde_json::json!({"id": request["id"], "src": id, "result": result});
                        if socket
                            .send(Message::Text(reply.to_string().into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        (host, sets)
    }

    /// ELYSIUM-476: vyhľadanie Shelly v sieti smie spustiť iba vlastník.
    #[tokio::test]
    async fn shelly_discovery_requires_a_household_owner() {
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.member_token = Some("m".repeat(32));
        let path = "/v1/adapters/shelly/discovery";
        assert_eq!(
            call(state.clone(), "GET", path, None, None).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(state, "GET", path, Some(&"m".repeat(32)), None)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
    }

    /// ELYSIUM-476: zariadenie Shelly sa spáruje a ovláda cez ten istý ledger
    /// povelov **bez Home Assistanta** a výsledok je potvrdený zariadením.
    #[tokio::test]
    async fn a_shelly_device_pairs_and_takes_commands_without_home_assistant() {
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.member_token = Some("m".repeat(32));
        assert!(state.ha_config.is_none());
        let owner = "o".repeat(32);
        let (host, sets) = fake_shelly("shellyplus1pm-a8032ab12345").await;
        let pair = |host: &str| serde_json::json!({"host": host}).to_string();

        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/adapters/shelly/devices",
                Some(&"m".repeat(32)),
                Some(pair(&host))
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/adapters/shelly/devices",
            Some(&owner),
            Some(pair("8.8.8.8")),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"], "invalid_host");

        let (status, body) = call(
            state.clone(),
            "POST",
            "/v1/adapters/shelly/devices",
            Some(&owner),
            Some(pair(&host)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["shelly_id"], "shellyplus1pm-a8032ab12345");
        assert_eq!(body["app"], "Plus1PM");
        let device_id = "shelly:shellyplus1pm-a8032ab12345:switch:0";
        assert_eq!(body["device_ids"], serde_json::json!([device_id]));

        // Spojenie naplní inventár; zariadenie je v zozname zariadení.
        let mut online = false;
        for _ in 0..200 {
            online = state.inventory.devices().await.iter().any(|device| {
                device.device_id == device_id && device.availability == ha::Availability::Online
            });
            if online {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(online);
        let (_, listed) = call(
            state.clone(),
            "GET",
            "/v1/adapters/shelly/devices",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(listed[0]["health"]["connected"], true);
        assert_eq!(listed[0]["name"], "Bojler");

        let (status, command) = call(
            state.clone(),
            "POST",
            "/v1/commands",
            Some(&owner),
            Some(
                serde_json::json!({
                    "household_id": "pilot-home", "device_id": device_id, "value": true,
                    "idempotency_key": "shelly-on-1", "correlation_id": "shelly-on-1"
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{command}");
        assert_eq!(command["status"], "device_confirmed");
        assert_eq!(*sets.lock().unwrap(), [true]);

        let (status, _) = call(
            state.clone(),
            "DELETE",
            "/v1/adapters/shelly/devices/shellyplus1pm-a8032ab12345",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(state.inventory.devices().await.is_empty());
        // Audit povelu ostal.
        assert_eq!(
            state
                .ledger
                .lock()
                .await
                .recent("pilot-home", 10)
                .unwrap()
                .len(),
            1
        );
        let (status, body) = call(
            state,
            "DELETE",
            "/v1/adapters/shelly/devices/shellyplus1pm-a8032ab12345",
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "shelly_not_paired");
    }

    #[tokio::test]
    async fn a_local_time_rule_runs_on_shelly_without_home_assistant() {
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        let owner = "o".repeat(32);
        let (host, sets) = fake_shelly("shellyplus1pm-a8032ab12345").await;
        let (status, _) = call(
            state.clone(),
            "POST",
            "/v1/adapters/shelly/devices",
            Some(&owner),
            Some(serde_json::json!({"host": host}).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let device_id = "shelly:shellyplus1pm-a8032ab12345:switch:0";
        for _ in 0..200 {
            if state.inventory.devices().await.iter().any(|device| {
                device.device_id == device_id && device.availability == ha::Availability::Online
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let now = Utc::now();
        let at =
            (now - chrono::Duration::minutes(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let plan = approved_plan(&at, 1, true).replace("ha:light.living", device_id);
        assert_eq!(
            call(
                state.clone(),
                "POST",
                "/v1/plans/approve",
                Some(&owner),
                Some(plan)
            )
            .await
            .0,
            StatusCode::CREATED
        );
        assert!(state.ha_config.is_none());
        {
            let ledger = state.ledger.lock().await;
            assert_eq!(
                rule_trigger::due(&ledger, "pilot-home", now).unwrap().len(),
                1
            );
        }
        assert_eq!(execute_rule_fires(&state, now).await.unwrap(), 1);
        assert_eq!(execute_rule_fires(&state, now).await.unwrap(), 0);
        assert_eq!(*sets.lock().unwrap(), [true]);
        let fire = {
            let ledger = state.ledger.lock().await;
            rule_trigger::recent_fires(&ledger, "pilot-home")
                .unwrap()
                .remove(0)
        };
        let run_id = plan_run::run_id_for_fire("plan:night", 1, &fire.occurrence_key);
        let (status, receipt) = call(
            state.clone(),
            "GET",
            &format!("/v1/plans/runs/{run_id}"),
            Some(&owner),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(receipt["state"], "completed");
        assert_eq!(receipt["steps"][0]["outcome"], "device_confirmed");

        // HA may be configured but disconnected. Its link state must not
        // disable the direct Shelly route or turn an HA failure into success.
        let mut outage = state.clone();
        outage.ha_config = Some(HaConfig {
            websocket_url: "ws://127.0.0.1:1/api/websocket".to_owned(),
            token: "unused".to_owned(),
        });
        outage.ha_link = Link::new(LinkState::Disconnected);
        let (status, inventory) =
            call(outage.clone(), "GET", "/v1/inventory", Some(&owner), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(inventory["home_assistant"]["state"], "disconnected");
        assert_eq!(inventory["devices"][0]["availability"], "online");

        let later = Utc::now();
        let at = (later - chrono::Duration::minutes(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let plan = approved_plan(&at, 2, false).replace("ha:light.living", device_id);
        assert_eq!(
            call(
                outage.clone(),
                "POST",
                "/v1/plans/approve",
                Some(&owner),
                Some(plan)
            )
            .await
            .0,
            StatusCode::CREATED
        );
        {
            let ledger = outage.ledger.lock().await;
            assert_eq!(
                rule_trigger::due(&ledger, "pilot-home", later)
                    .unwrap()
                    .len(),
                1
            );
        }
        assert_eq!(execute_rule_fires(&outage, later).await.unwrap(), 1);
        assert_eq!(*sets.lock().unwrap(), [true, false]);

        let local = outage
            .inventory
            .devices()
            .await
            .into_iter()
            .find(|device| device.device_id == device_id)
            .unwrap();
        let ha_light = pilot_light("ha:light.living", "HA light");
        outage.inventory = Inventory::with(vec![local, ha_light]);
        let (status, command) = call(
            outage,
            "POST",
            "/v1/commands",
            Some(&owner),
            Some(
                serde_json::json!({
                    "household_id": "pilot-home", "device_id": "ha:light.living",
                    "value": false, "idempotency_key": "ha-outage",
                    "correlation_id": "ha-outage"
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(command["status"], "failed");
        assert_eq!(command["reason"], "ha_unavailable");
    }

    /// ELYSIUM-483: audit vydaní vidí iba vlastník a nesie verziu, schému a
    /// hranicu návratu tohto binára.
    #[tokio::test]
    async fn the_release_audit_is_owner_only() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        state.member_token = Some("m".repeat(32));
        state.guest_token = Some("g".repeat(32));
        {
            let mut ledger = state.ledger.lock().await;
            upgrade::record_start(
                &mut ledger,
                &upgrade::Prepared::default(),
                "0.0.0-test",
                Utc::now(),
            )
            .unwrap();
        }

        assert_eq!(
            call(state.clone(), "GET", "/v1/system/releases", None, None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        for token in ["m".repeat(32), "g".repeat(32), "r".repeat(32)] {
            assert_eq!(
                call(
                    state.clone(),
                    "GET",
                    "/v1/system/releases",
                    Some(&token),
                    None
                )
                .await
                .0,
                StatusCode::FORBIDDEN
            );
        }
        let owner = "o".repeat(32);
        let (status, body) = call(state, "GET", "/v1/system/releases", Some(&owner), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["app_version"], "0.0.0-test");
        assert_eq!(body["schema_version"], genesis_core::ledger::SCHEMA_VERSION);
        assert_eq!(body["downgrade_floor"], upgrade::DOWNGRADE_FLOOR);
        assert_eq!(body["events"][0]["event"], "installed");
    }

    /// Prehľad záloh má tú istú rolu ako ich vytvorenie, a prázdny zoznam sa
    /// nesmie zliať s nenastaveným priečinkom.
    #[tokio::test]
    async fn the_backup_listing_is_owner_only_and_newest_first() {
        let mut state = test_state(Some("r".repeat(32)));
        state.write_token = Some("o".repeat(32));
        state.member_token = Some("m".repeat(32));
        state.guest_token = Some("g".repeat(32));
        let owner = "o".repeat(32);

        assert_eq!(
            call(state.clone(), "GET", "/v1/backup", None, None).await.0,
            StatusCode::UNAUTHORIZED
        );
        for token in ["m".repeat(32), "g".repeat(32), "r".repeat(32)] {
            assert_eq!(
                call(state.clone(), "GET", "/v1/backup", Some(&token), None)
                    .await
                    .0,
                StatusCode::FORBIDDEN,
                "token {token} saw the backups"
            );
        }
        // Nenastavený priečinok je 503. Prázdne pole by tvrdilo, že zálohovanie
        // funguje a nikto ho nepoužil.
        assert_eq!(
            call(state.clone(), "GET", "/v1/backup", Some(&owner), None)
                .await
                .0,
            StatusCode::SERVICE_UNAVAILABLE
        );

        let directory =
            std::env::temp_dir().join(format!("genesis-api-backups-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        state.backup_dir = Some(Arc::new(directory.clone()));

        // Nastavený priečinok bez zálohy je prázdny zoznam, nie chyba.
        let (status, listed) = call(state.clone(), "GET", "/v1/backup", Some(&owner), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed, serde_json::json!([]));

        call(state.clone(), "POST", "/v1/backup", Some(&owner), None).await;
        let (status, listed) = call(state, "GET", "/v1/backup", Some(&owner), None).await;
        assert_eq!(status, StatusCode::OK);
        let rows = listed.as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0]["bytes"].as_u64().unwrap() > 0);
        assert!(rows[0]["at"].as_str().unwrap().ends_with('Z'));
        // V odpovedi nie je žiaden token, hoci cesta v nej je.
        assert!(!listed.to_string().contains(&owner));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn an_unconfigured_unit_reports_unavailable_not_unauthorized() {
        let state = test_state(None);
        // Bez jediného nastaveného tokenu nie je čo autorizovať — ani keď
        // hlavička chýba, ani keď niečo nesie.
        for token in [None, Some("whatever")] {
            assert_eq!(
                call(state.clone(), "GET", "/v1/devices", token, None)
                    .await
                    .0,
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }

    /// Povel v ledgeri pre testy prehľadu. Pomenované polia zostávajú v teste,
    /// aby bolo vidieť, že prehľad nemieša domácnosti.
    async fn seed_command(state: &AppState, household_id: &str, command_id: &str, device_id: &str) {
        state
            .ledger
            .lock()
            .await
            .accept(CommandRequest {
                household_id: household_id.to_owned(),
                command_id: command_id.to_owned(),
                device_id: device_id.to_owned(),
                capability_id: "power".to_owned(),
                value: Value::Bool(true),
                actor: Actor {
                    actor_type: ActorType::User,
                    actor_id: "pilot-member".to_owned(),
                },
                idempotency_key: format!("key-{command_id}"),
                correlation_id: format!("corr-{command_id}"),
            })
            .unwrap();
    }

    #[tokio::test]
    async fn the_command_overview_is_scoped_newest_first_and_admits_an_uncertain_result() {
        let token = "c".repeat(32);
        let state = test_state(Some(token.clone()));
        seed_command(&state, "pilot-home", "cmd-one", "ha:light.hall").await;
        seed_command(&state, "pilot-home", "cmd-two", "ha:light.living").await;
        // Iná domácnosť je v tej istej databáze a do prehľadu sa dostať nesmie.
        seed_command(&state, "other-home", "cmd-three", "ha:light.attic").await;
        // Prvý povel sa prizná ako neistý. Prijatý bol ako prvý, ale hýbal sa
        // naposledy, a prehľad má viesť to, čo sa hýbalo naposledy.
        state
            .ledger
            .lock()
            .await
            .transition(
                "cmd-one",
                genesis_core::ledger::Status::Unknown,
                Actor {
                    actor_type: ActorType::Service,
                    actor_id: "genesis-core".to_owned(),
                },
                None,
                Some("no_result".to_owned()),
            )
            .unwrap();

        let (status, body) = call(state.clone(), "GET", "/v1/commands", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        let commands = body.as_array().unwrap();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0]["request"]["command_id"], "cmd-one");
        assert_eq!(commands[0]["status"], "unknown");
        assert_eq!(commands[0]["reason"], "no_result");
        assert_eq!(commands[0]["request"]["correlation_id"], "corr-cmd-one");
        assert_eq!(commands[1]["request"]["command_id"], "cmd-two");

        // Prehľad je za tokenom ako všetko ostatné o domácnosti.
        let (unauthorized, _) = call(state.clone(), "GET", "/v1/commands", None, None).await;
        assert_eq!(unauthorized, StatusCode::UNAUTHORIZED);
        // Strop drží aj vtedy, keď si ho volajúci nastaví sám.
        let (capped, body) =
            call(state, "GET", "/v1/commands?limit=5000", Some(&token), None).await;
        assert_eq!(capped, StatusCode::OK);
        assert_eq!(body.as_array().unwrap().len(), 2);
    }

    fn pilot_light(device_id: &str, name: &str) -> ha::Device {
        ha::Device {
            device_id: device_id.to_owned(),
            provider: "home_assistant",
            provider_device_ref: device_id.trim_start_matches("ha:").to_owned(),
            name: name.to_owned(),
            capability_id: "power",
            capability_type: "switch",
            writable: true,
            power: Some(true),
            observed_at: Some("2026-09-30T09:05:00Z".to_owned()),
            received_at: "2026-09-30T09:05:00Z".to_owned(),
            state_source: ha::StateSource::HaSnapshot,
            availability: ha::Availability::Online,
        }
    }

    fn pilot_rooms() -> RegistrySnapshot {
        RegistrySnapshot {
            location_name: Some("Doma".to_owned()),
            time_zone: None,
            areas: vec![
                ha::Area {
                    area_id: "ha:living_room".to_owned(),
                    name: "Obývačka".to_owned(),
                },
                // Miestnosť, v ktorej zatiaľ nič nie je. V domácnosti existuje.
                ha::Area {
                    area_id: "ha:bedroom".to_owned(),
                    name: "Spálňa".to_owned(),
                },
            ],
            area_of_device: [("ha:light.living".to_owned(), "ha:living_room".to_owned())]
                .into_iter()
                .collect(),
            source_key_of_device: Default::default(),
            hardware_ref_of_device: Default::default(),
            hardware_ref_of_sensor: Default::default(),
            partial: false,
        }
    }

    #[tokio::test]
    async fn the_inventory_joins_rooms_onto_devices_and_keeps_empty_rooms() {
        let token = "f".repeat(32);
        let mut state = test_state(Some(token.clone()));
        state.inventory = Inventory::with(vec![
            pilot_light("ha:light.living", "Veľké svetlo"),
            // Bez miestnosti — v Home Assistante ju nemá.
            pilot_light("ha:switch.plug", "Zásuvka"),
        ]);
        state.ha_registry = Registry::with(pilot_rooms());
        state.ha_link = Link::new(LinkState::Connected);

        let (status, body) = call(state.clone(), "GET", "/v1/inventory", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        // Domácnosť sa pomenúva podľa Home Assistanta, nie podľa panela.
        assert_eq!(body["household"]["household_id"], "pilot-home");
        assert_eq!(body["household"]["name"], "Doma");

        let areas = body["areas"].as_array().unwrap();
        assert_eq!(areas.len(), 2);
        assert_eq!(areas[0]["area_id"], "ha:living_room");
        assert_eq!(
            areas[0]["device_ids"],
            serde_json::json!(["ha:light.living"])
        );
        // Prázdna miestnosť zostáva v odpovedi.
        assert_eq!(areas[1]["area_id"], "ha:bedroom");
        assert_eq!(areas[1]["device_ids"], serde_json::json!([]));

        let devices = body["devices"].as_array().unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0]["device_id"], "ha:light.living");
        assert_eq!(devices[0]["area_name"], "Obývačka");
        // Zariadenie bez miestnosti sa k žiadnej nepriradí, ani k vymyslenej.
        assert_eq!(devices[1]["device_id"], "ha:switch.plug");
        assert_eq!(devices[1]["area_id"], Value::Null);
        assert_eq!(devices[1]["area_name"], Value::Null);
        // Pôvodný tvar zariadenia zostáva; miestnosť sú dve nové polia.
        assert_eq!(devices[0]["availability"], "online");
        assert_eq!(devices[0]["power"], true);

        assert_eq!(body["home_assistant"]["state"], "connected");
        assert_eq!(body["home_assistant"]["rooms_incomplete"], false);

        // To isté pripojenie miestnosti vidí aj pôvodný inventár zariadení.
        let (status, body) = call(state, "GET", "/v1/devices", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body[0]["area_name"], "Obývačka");
    }

    #[tokio::test]
    async fn an_empty_household_is_not_the_same_as_a_lost_connection() {
        let token = "g".repeat(32);
        // Spojené a naozaj prázdne: v domácnosti nie je žiadne svetlo ani zásuvka.
        let mut empty = test_state(Some(token.clone()));
        empty.ha_link = Link::new(LinkState::Connected);
        let (status, body) = call(empty, "GET", "/v1/inventory", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["devices"], serde_json::json!([]));
        assert_eq!(body["areas"], serde_json::json!([]));
        assert_eq!(body["home_assistant"]["state"], "connected");

        // Nespojené: zariadenia môžu existovať, len ich nevidíme. Odpoveď je
        // rovnako prázdna, a práve preto musí niesť stav prepojenia.
        let mut lost = test_state(Some(token.clone()));
        lost.ha_link = Link::new(LinkState::Disconnected);
        let (status, body) = call(lost, "GET", "/v1/inventory", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["devices"], serde_json::json!([]));
        assert_eq!(body["home_assistant"]["state"], "disconnected");

        // Registre neprečítané celé: domácnosť miestnosti má, my ich nevieme.
        let mut blind = test_state(Some(token.clone()));
        blind.ha_link = Link::new(LinkState::Connected);
        blind.inventory = Inventory::with(vec![pilot_light("ha:light.living", "Veľké svetlo")]);
        blind.ha_registry = Registry::with(RegistrySnapshot {
            partial: true,
            ..Default::default()
        });
        let (status, body) = call(blind, "GET", "/v1/inventory", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["areas"], serde_json::json!([]));
        assert_eq!(body["home_assistant"]["rooms_incomplete"], true);
        assert_eq!(body["household"]["name"], Value::Null);
        // Zariadenie je ovládateľné aj bez miestnosti.
        assert_eq!(body["devices"][0]["writable"], true);
    }

    #[tokio::test]
    async fn the_inventory_needs_a_token_and_a_guest_may_read_but_not_command() {
        let mut state = test_state(None);
        let guest = "h".repeat(32);
        state.guest_token = Some(guest.clone());
        state.inventory = Inventory::with(vec![pilot_light("ha:light.living", "Veľké svetlo")]);
        state.ha_registry = Registry::with(pilot_rooms());

        let (unauthorized, _) = call(state.clone(), "GET", "/v1/inventory", None, None).await;
        assert_eq!(unauthorized, StatusCode::UNAUTHORIZED);

        // Rola rozhoduje o ovládaní, nie o tom, či člen domácnosti vidí, čo v nej
        // je — rovnako ako pri prehľade prístupov.
        let (readable, body) =
            call(state.clone(), "GET", "/v1/inventory", Some(&guest), None).await;
        assert_eq!(readable, StatusCode::OK);
        assert_eq!(body["devices"][0]["area_name"], "Obývačka");

        let (forbidden, _) = call(
            state,
            "POST",
            "/v1/commands",
            Some(&guest),
            Some(
                serde_json::json!({
                    "household_id": "pilot-home",
                    "device_id": "ha:light.living",
                    "value": false,
                    "idempotency_key": "guest-1",
                    "correlation_id": "guest-1"
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(forbidden, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn proactive_suggestion_is_claimed_once_with_evidence_and_no_command() {
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.ha_link = Link::new(LinkState::Disconnected);
        let (first, suggestion) = call(
            state.clone(),
            "POST",
            "/v1/voice/suggestions/next",
            Some(&"o".repeat(32)),
            None,
        )
        .await;
        assert_eq!(first, StatusCode::OK);
        assert_eq!(suggestion["source"], "home_assistant_link");
        assert_eq!(suggestion["observed_link_state"], "disconnected");
        assert_eq!(suggestion["action_executed"], false);
        let (second, repeated) = call(
            state.clone(),
            "POST",
            "/v1/voice/suggestions/next",
            Some(&"o".repeat(32)),
            None,
        )
        .await;
        assert_eq!(second, StatusCode::OK);
        assert_eq!(repeated, Value::Null);
        assert!(state
            .ledger
            .lock()
            .await
            .recent("pilot-home", 10)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn alert_preference_is_owner_only_and_persists_without_hiding_outage() {
        let mut state = test_state(None);
        state.write_token = Some("o".repeat(32));
        state.guest_token = Some("g".repeat(32));
        state.ha_link = Link::new(LinkState::Disconnected);
        let input = serde_json::json!({"proactive_suggestions_enabled":false}).to_string();
        let (guest, _) = call(
            state.clone(),
            "PUT",
            "/v1/alerts/preferences",
            Some(&"g".repeat(32)),
            Some(input.clone()),
        )
        .await;
        assert_eq!(guest, StatusCode::FORBIDDEN);
        let (updated, feed) = call(
            state.clone(),
            "PUT",
            "/v1/alerts/preferences",
            Some(&"o".repeat(32)),
            Some(input),
        )
        .await;
        assert_eq!(updated, StatusCode::OK);
        assert_eq!(feed["proactive_suggestions_enabled"], false);
        assert_eq!(feed["noncritical"].as_array().unwrap().len(), 1);
        assert!(feed["suggestions"].as_array().unwrap().is_empty());
        let (read, repeated) = call(
            state.clone(),
            "GET",
            "/v1/alerts",
            Some(&"g".repeat(32)),
            None,
        )
        .await;
        assert_eq!(read, StatusCode::OK);
        assert_eq!(
            repeated["noncritical"][0]["alert_id"],
            feed["noncritical"][0]["alert_id"]
        );
        assert_eq!(repeated["proactive_suggestions_enabled"], false);
    }

    #[tokio::test]
    async fn a_healthy_unit_does_not_claim_home_assistant_is_connected() {
        let token = "d".repeat(32);
        let state = test_state(Some(token.clone()));
        // `/health` je zelené a nemá o Home Assistantovi čo povedať; presne
        // preto stav prepojenia nesmie visieť na ňom.
        let health = app(state.clone())
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        let bytes = to_bytes(health.into_body(), 1024).await.unwrap();
        let health: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(health["status"], "ok");
        assert_eq!(health["version"], "0.0.0-test");
        assert!(health.get("home_assistant").is_none());

        let (unauthorized, _) = call(state.clone(), "GET", "/v1/diagnostics", None, None).await;
        assert_eq!(unauthorized, StatusCode::UNAUTHORIZED);

        let (status, body) = call(state, "GET", "/v1/diagnostics", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        // Jednotka bez HA konfigurácie nie je pokazená, je nespojená — a hlási
        // to inak než spadnuté sedenie.
        assert_eq!(body["unit"]["home_assistant_configured"], false);
        assert_eq!(body["home_assistant"]["state"], "not_configured");
        assert_eq!(body["home_assistant"]["last_error"], Value::Null);
        assert_eq!(body["home_assistant"]["last_inventory_at"], Value::Null);
        assert_eq!(body["unit"]["household_id"], "pilot-home");
        // ELYSIUM-483: verzia app, nie verzia crate, a schéma databázy.
        assert_eq!(body["unit"]["version"], "0.0.0-test");
        assert_eq!(
            body["unit"]["schema_version"],
            genesis_core::ledger::SCHEMA_VERSION
        );
        assert_eq!(
            body["health"]["adapter"]["reason_code"],
            "ha_not_configured"
        );
    }

    #[tokio::test]
    async fn diagnostics_reports_a_dropped_link_while_the_unit_still_answers() {
        let token = "e".repeat(32);
        let mut state = test_state(Some(token.clone()));
        state.ha_config = Some(HaConfig {
            websocket_url: "ws://supervisor/core/websocket".to_owned(),
            token: "supervisor-token".to_owned(),
        });
        state.ha_link = Link::new(LinkState::Disconnected);

        let (status, body) = call(state, "GET", "/v1/diagnostics", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["unit"]["home_assistant_configured"], true);
        assert_eq!(body["home_assistant"]["state"], "disconnected");
        assert_eq!(body["home_assistant"]["last_inventory_devices"], 0);
        assert_eq!(
            body["health"]["adapter"]["reason_code"],
            "ha_connection_lost"
        );
        // Diagnostika nesmie vydať ani adresu, ani token prepojenia.
        let serialized = body.to_string();
        assert!(!serialized.contains("supervisor-token"));
        assert!(!serialized.contains("ws://"));
    }

    // --- ELYSIUM-355: Behavior rozhodnutie cez autentifikovaný kanál ---

    const BEHAVIOR_SECRET: &str = "behavior-secret-of-at-least-32-chars";

    fn behavior_state() -> AppState {
        let mut state = test_state(Some("r".repeat(32)));
        state.behavior_channel = Some(Arc::new(
            BehaviorChannel::new("behavior-1".to_owned(), BEHAVIOR_SECRET.to_owned()).unwrap(),
        ));
        state
    }

    fn decision_body(
        household_id: &str,
        valid_from: &str,
        expires_at: &str,
        operation: &str,
    ) -> String {
        serde_json::json!({
            "schema_version": "1.0",
            "decision_id": "3f5a8c1e-9b2d-4c7a-8e1f-0d6b4a2c9e77",
            "issuer": "behavior-engine",
            "household_id": household_id,
            "central_unit_id": "8c1f2d3e-4a5b-6c7d-8e9f-0a1b2c3d4e5f",
            "subject_id": "11111111-2222-3333-4444-555555555555",
            "device_id": "ha:light.living",
            "capability_id": "power",
            "requested_value": true,
            "operation": operation,
            "valid_from": valid_from,
            "expires_at": expires_at,
            "reason_code": "goal_reward_unlock",
            "idempotency_key": "behavior:3f5a8c1e",
            "required_confirmation": "device"
        })
        .to_string()
    }

    /// Kontrakt žiada UTC so `Z`, nie s `+00:00` — inak `valid_from` a
    /// `expires_at` neprejdú validáciou.
    fn utc_z(moment: chrono::DateTime<Utc>) -> String {
        moment.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    fn open_window() -> (String, String) {
        let now = Utc::now();
        (
            utc_z(now - chrono::Duration::minutes(1)),
            utc_z(now + chrono::Duration::hours(1)),
        )
    }

    /// Podpíše a odošle rozhodnutie presne tak, ako to robí FastAPI klient.
    async fn post_decision(
        state: AppState,
        body: &str,
        sign_with: Option<&BehaviorChannel>,
    ) -> (StatusCode, Value) {
        let timestamp = Utc::now().to_rfc3339();
        let mut request = Request::builder()
            .method("POST")
            .uri(behavior_channel::DECISIONS_PATH)
            .header("content-type", "application/json");
        if let Some(channel) = sign_with {
            request = request
                .header("x-genesis-key-id", channel.key_id())
                .header("x-genesis-timestamp", &timestamp)
                .header(
                    "x-genesis-signature",
                    channel.sign_hex(
                        behavior_channel::DECISIONS_PATH,
                        &timestamp,
                        body.as_bytes(),
                    ),
                );
        }
        let response = app(state)
            .oneshot(request.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    type FakeSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    async fn fake_send(socket: &mut FakeSocket, value: Value) {
        use futures_util::SinkExt;
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await
            .unwrap();
    }

    async fn fake_read(socket: &mut FakeSocket) -> Value {
        use futures_util::StreamExt;
        let frame = socket.next().await.unwrap().unwrap();
        serde_json::from_str(frame.to_text().unwrap()).unwrap()
    }

    /// Home Assistant, ktorý povel prijme a potvrdí zmenu na zariadení.
    /// `calls` spočíta, koľko `call_service` naozaj odišlo — to je jediný spôsob,
    /// ako dokázať, že duplikát neprepol zariadenie druhý raz.
    fn confirming_home_assistant(
        connections: usize,
    ) -> (
        HaConfig,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio_tungstenite::accept_async;

        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..connections {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let mut socket = accept_async(stream).await.unwrap();
                fake_send(&mut socket, serde_json::json!({"type":"auth_required"})).await;
                assert_eq!(fake_read(&mut socket).await["type"], "auth");
                fake_send(&mut socket, serde_json::json!({"type":"auth_ok"})).await;
                assert_eq!(fake_read(&mut socket).await["type"], "subscribe_events");
                fake_send(
                    &mut socket,
                    serde_json::json!({"id":1,"type":"result","success":true}),
                )
                .await;
                let command = fake_read(&mut socket).await;
                assert_eq!(command["type"], "call_service");
                counted.fetch_add(1, Ordering::SeqCst);
                fake_send(&mut socket, serde_json::json!({"id":1,"type":"event","event":{"context":{"id":"ctx-1"},"data":{"entity_id":"light.living","new_state":{"state":"on"}}}})).await;
                fake_send(&mut socket, serde_json::json!({"id":2,"type":"result","success":true,"result":{"context":{"id":"ctx-1"},"response":null}})).await;
            }
        });
        (
            HaConfig {
                websocket_url: format!("ws://{address}/api/websocket"),
                token: "ha-token".to_owned(),
            },
            calls,
            server,
        )
    }

    fn living_room_light() -> ha::Device {
        ha::Device {
            device_id: "ha:light.living".to_owned(),
            provider: "home_assistant",
            provider_device_ref: "light.living".to_owned(),
            name: "Veľké svetlo".to_owned(),
            capability_id: "power",
            capability_type: "switch",
            writable: true,
            power: Some(false),
            observed_at: Some("2026-09-30T09:05:00Z".to_owned()),
            received_at: "2026-09-30T09:05:00Z".to_owned(),
            state_source: ha::StateSource::HaSnapshot,
            availability: ha::Availability::Online,
        }
    }

    #[tokio::test]
    async fn a_signed_decision_opens_a_grant_and_the_duplicate_commands_nothing() {
        use std::sync::atomic::Ordering;

        let (ha_config, calls, server) = confirming_home_assistant(1);
        let mut state = behavior_state();
        state.ha_config = Some(ha_config);
        state.inventory = Inventory::with(vec![living_room_light()]);
        let channel =
            BehaviorChannel::new("behavior-1".to_owned(), BEHAVIOR_SECRET.to_owned()).unwrap();
        let (from, until) = open_window();
        let body = decision_body("pilot-home", &from, &until, "apply");

        let (status, receipt) = post_decision(state.clone(), &body, Some(&channel)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(receipt["outcome"], "granted");
        assert_eq!(receipt["reason_code"], "goal_reward_unlock");
        assert_eq!(receipt["command"]["status"], "device_confirmed");
        // Potvrdený unlock posunie grant na `active`: prístup je otvorený a pri
        // expirácii ho bude treba zavrieť.
        assert_eq!(receipt["access"]["grant"]["state"], "active");
        assert_eq!(receipt["access"]["grant"]["unlock_confirmed"], true);
        let command_id = receipt["command"]["request"]["command_id"].clone();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Duplicitné doručenie: ten istý grant, ten istý povel, a k Home
        // Assistantovi nešlo nič druhé.
        let (status, again) = post_decision(state, &body, Some(&channel)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again["command"]["request"]["command_id"], command_id);
        assert_eq!(again["command"]["status"], "device_confirmed");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
    }

    fn revert_body(from: &str, until: &str) -> String {
        let mut body: Value =
            serde_json::from_str(&decision_body("pilot-home", from, until, "revert")).unwrap();
        body["decision_id"] = Value::String("7a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d".into());
        body["requested_value"] = Value::Bool(false);
        body["reason_code"] = Value::String("goal_deleted".into());
        body["idempotency_key"] = Value::String("behavior:revert-7a1b".into());
        body.to_string()
    }

    #[tokio::test]
    async fn a_revert_is_withdrawn_only_when_the_device_confirms_it() {
        let (fake, ha_config) = FakeHa::start(&[("light.living", false)]).await;
        let mut state = behavior_state();
        state.ha_config = Some(ha_config);
        state.inventory = Inventory::with(vec![living_room_light()]);
        let channel =
            BehaviorChannel::new("behavior-1".to_owned(), BEHAVIOR_SECRET.to_owned()).unwrap();
        let (from, until) = open_window();
        let apply = decision_body("pilot-home", &from, &until, "apply");
        let (_, granted) = post_decision(state.clone(), &apply, Some(&channel)).await;
        assert_eq!(granted["outcome"], "granted");
        assert!(fake.power("light.living"));

        let (status, receipt) =
            post_decision(state.clone(), &revert_body(&from, &until), Some(&channel)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(receipt["outcome"], "withdrawn");
        assert_eq!(receipt["access"]["grant"]["state"], "relocked");
        assert!(!fake.power("light.living"));
    }

    #[tokio::test]
    async fn an_unconfirmed_revert_is_not_reported_as_withdrawn() {
        let (fake, ha_config) = FakeHa::start(&[("light.living", false)]).await;
        let mut state = behavior_state();
        state.ha_config = Some(ha_config);
        state.inventory = Inventory::with(vec![living_room_light()]);
        let channel =
            BehaviorChannel::new("behavior-1".to_owned(), BEHAVIOR_SECRET.to_owned()).unwrap();
        let (from, until) = open_window();
        let apply = decision_body("pilot-home", &from, &until, "apply");
        post_decision(state.clone(), &apply, Some(&channel)).await;
        // Home Assistant is down while Behavior tears the goal down.
        *fake.drop_connections.lock().unwrap() = 1;
        let (status, receipt) =
            post_decision(state.clone(), &revert_body(&from, &until), Some(&channel)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(receipt["outcome"], "withdrawn_unconfirmed");
        assert_eq!(receipt["access"]["grant"]["state"], "relock_pending");
        assert_eq!(
            receipt["access"]["open_incidents"][0]["kind"],
            "relock_uncertain"
        );
        // The access is still open in the world and visible as critical.
        assert!(fake.power("light.living"));
        let (_, alerts) = call(state, "GET", "/v1/alerts", Some(&"r".repeat(32)), None).await;
        assert_eq!(alerts["critical"][0]["reason_code"], "relock_uncertain");
    }

    #[tokio::test]
    async fn a_decision_without_a_valid_signature_does_not_reach_the_ledger() {
        let channel =
            BehaviorChannel::new("behavior-1".to_owned(), BEHAVIOR_SECRET.to_owned()).unwrap();
        let (from, until) = open_window();
        let body = decision_body("pilot-home", &from, &until, "apply");

        // Bez podpisu.
        let state = behavior_state();
        let (status, receipt) = post_decision(state.clone(), &body, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(receipt["outcome"], "refused");
        assert_eq!(receipt["reason_code"], "signature_malformed");

        // Podpísané iným tajomstvom.
        let impostor = BehaviorChannel::new("behavior-1".to_owned(), "i".repeat(40)).unwrap();
        let (status, receipt) = post_decision(state.clone(), &body, Some(&impostor)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(receipt["reason_code"], "signature_rejected");

        // Platný podpis, ale telo sa po podpise zmenilo.
        let timestamp = Utc::now().to_rfc3339();
        let response = app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(behavior_channel::DECISIONS_PATH)
                    .header("content-type", "application/json")
                    .header("x-genesis-key-id", "behavior-1")
                    .header("x-genesis-timestamp", &timestamp)
                    .header(
                        "x-genesis-signature",
                        channel.sign_hex(
                            behavior_channel::DECISIONS_PATH,
                            &timestamp,
                            body.as_bytes(),
                        ),
                    )
                    .body(Body::from(body.replace("light.living", "switch.boiler")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // Nič z toho nezaložilo povel.
        assert!(state
            .ledger
            .lock()
            .await
            .recent("pilot-home", 10)
            .unwrap()
            .is_empty());

        // Jednotka bez Behavior kanála sa nehlási ako neoprávnená, ale ako
        // nedostupná — nie je pokazená, len nie je prepojená.
        let (status, receipt) = post_decision(test_state(None), &body, Some(&channel)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(receipt["reason_code"], "behavior_channel_not_configured");
    }

    #[tokio::test]
    async fn a_foreign_household_or_another_unit_is_refused_before_execution() {
        let channel =
            BehaviorChannel::new("behavior-1".to_owned(), BEHAVIOR_SECRET.to_owned()).unwrap();
        let (from, until) = open_window();

        let state = behavior_state();
        let foreign = decision_body("other-home", &from, &until, "apply");
        let (status, receipt) = post_decision(state.clone(), &foreign, Some(&channel)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(receipt["reason_code"], "other_household");
        assert_eq!(receipt["outcome"], "refused");

        // Domácnosť môže mať viac jednotiek; rozhodnutie pre inú sem nepatrí.
        let mut other_unit = behavior_state();
        other_unit.central_unit_id = Some("99999999-8888-7777-6666-555555555555".to_owned());
        let body = decision_body("pilot-home", &from, &until, "apply");
        let (status, receipt) = post_decision(other_unit, &body, Some(&channel)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(receipt["reason_code"], "other_central_unit");

        // Ani jedno neprišlo do ledgeru.
        assert!(state
            .ledger
            .lock()
            .await
            .recent("pilot-home", 10)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn an_expired_decision_is_not_executed() {
        let channel =
            BehaviorChannel::new("behavior-1".to_owned(), BEHAVIOR_SECRET.to_owned()).unwrap();
        let mut state = behavior_state();
        // HA je nastavený, takže odmietnutie nemôže byť „chýba HA".
        state.ha_config = Some(HaConfig {
            websocket_url: "ws://127.0.0.1:1/api/websocket".to_owned(),
            token: "ha-token".to_owned(),
        });
        state.inventory = Inventory::with(vec![living_room_light()]);
        let now = Utc::now();
        let body = decision_body(
            "pilot-home",
            &utc_z(now - chrono::Duration::hours(3)),
            &utc_z(now - chrono::Duration::hours(2)),
            "apply",
        );
        let (status, receipt) = post_decision(state.clone(), &body, Some(&channel)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(receipt["reason_code"], "decision_not_applicable");
        assert_eq!(receipt["outcome"], "refused");
        // Dôvod sa Behavioru povie, aby nešpekuloval.
        assert!(receipt["detail"]
            .as_str()
            .unwrap()
            .contains("window is not open"));
        assert!(state
            .ledger
            .lock()
            .await
            .recent("pilot-home", 10)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn a_home_assistant_outage_is_recorded_and_reported_not_swallowed() {
        let channel =
            BehaviorChannel::new("behavior-1".to_owned(), BEHAVIOR_SECRET.to_owned()).unwrap();
        let (from, until) = open_window();
        let body = decision_body("pilot-home", &from, &until, "apply");

        // Jednotka bez HA konfigurácie povel ani nezaloží.
        let (status, receipt) = post_decision(behavior_state(), &body, Some(&channel)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(receipt["reason_code"], "home_assistant_not_configured");

        // HA nastavený, ale zariadenie v inventári nie je — presne to, čo vidí
        // jednotka po strate sedenia. Rozhodnutie sa zapíše a povel skončí
        // `failed`; Behavior dostane `not_executed`, nie ticho.
        let mut blind = behavior_state();
        blind.ha_config = Some(HaConfig {
            websocket_url: "ws://127.0.0.1:1/api/websocket".to_owned(),
            token: "ha-token".to_owned(),
        });
        let (status, receipt) = post_decision(blind.clone(), &body, Some(&channel)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(receipt["outcome"], "not_executed");
        assert_eq!(receipt["command"]["status"], "failed");
        assert_eq!(receipt["command"]["reason"], "device_unavailable");
        // Výpadok je v ledgeri, nie len v odpovedi.
        let recorded = blind.ledger.lock().await.recent("pilot-home", 10).unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].reason.as_deref(), Some("device_unavailable"));
    }

    #[tokio::test]
    async fn health_returns_json() {
        let response = app(test_state(None))
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/json");
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "ok");
        assert_eq!(json["service"], "genesis-core");
    }

    #[tokio::test]
    async fn panel_index_uses_the_ingress_base_path() {
        let mut state = test_state(None);
        state.panel_index = Some(Arc::new(
            "<base href=\"/\"><script src=\"flutter_bootstrap.js\"></script>".to_owned(),
        ));
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-ingress-path",
            "/api/hassio_ingress/pilot".parse().unwrap(),
        );
        let Html(html) = panel_home(State(state.clone()), headers).await;
        assert!(html.contains("<base href=\"/api/hassio_ingress/pilot/\">"));

        let mut forged = HeaderMap::new();
        forged.insert("x-ingress-path", "/\"><script>".parse().unwrap());
        let Html(html) = panel_home(State(state), forged).await;
        assert!(html.contains("<base href=\"/\">"));
    }

    #[tokio::test]
    async fn ingress_rejects_requests_outside_the_supervisor_proxy() {
        for (peer, expected) in [
            ("172.30.32.2:40000", StatusCode::OK),
            ("172.30.32.3:40000", StatusCode::FORBIDDEN),
        ] {
            let response = with_ingress_guard(app(test_state(None)), true)
                .oneshot(
                    Request::builder()
                        .uri("/health")
                        .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
    }
}
