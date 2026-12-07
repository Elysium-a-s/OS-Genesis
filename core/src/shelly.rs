//! ELYSIUM-476: prvý natívny lokálny adaptér, Shelly Gen2 a novšie cez
//! lokálne RPC, bez Home Assistanta a bez cloudu.
//!
//! Shelly Gen2+ vystavuje JSON-RPC 2.0 na `ws://<adresa>/rpc`. Adaptér ho
//! používa na všetko:
//!
//! * **párovanie:** vlastník zadá adresu, Genesis prečíta
//!   `Shelly.GetDeviceInfo` a `Shelly.GetStatus` a zapamätá si zariadenie
//!   podľa jeho trvalého `id`,
//! * **stav a udalosti:** jedno trvalé spojenie na zariadenie. Po prvom
//!   volaní posiela zariadenie `NotifyStatus` pri každej zmene a Genesis sa ho
//!   každých 30 sekúnd pýta na celý stav. Keď spojenie padne, zariadenie je
//!   `offline` a nie posledný známy stav,
//! * **povel:** `Switch.Set` na samostatnom spojení. Odpoveď zariadenia je
//!   potvrdenie poskytovateľa. Nové čítanie `Switch.GetStatus` s požadovanou
//!   hodnotou a zdrojom `WS_in` je pozorovanie zariadenia. Čokoľvek iné je
//!   `unknown`, nie úspech.
//!
//! Zariadenie so zapnutým heslom (`auth_en`) sa zatiaľ nespáruje: Genesis by
//! musel heslo uložiť a overovať sa digestom. Je to vedome ďalší krok.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use futures_util::{SinkExt, StreamExt};
use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::{
    ha::{Availability, Device, Inventory, StateSource},
    ledger::{Actor, Evidence, EvidenceKind, Ledger, LedgerError, Snapshot, Status},
};

pub const PROVIDER: &str = "shelly";
/// Prefix `device_id` všetkých zariadení Shelly v Genesis.
pub const DEVICE_PREFIX: &str = "shelly:";

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS shelly_devices (
       shelly_id TEXT PRIMARY KEY,
       household_id TEXT NOT NULL,
       host TEXT NOT NULL,
       model TEXT NOT NULL,
       app TEXT NOT NULL,
       generation INTEGER NOT NULL,
       firmware TEXT NOT NULL,
       name TEXT,
       switches_json TEXT NOT NULL,
       paired_at TEXT NOT NULL,
       paired_by TEXT NOT NULL
     );";

/// Jedno volanie RPC musí skončiť do tejto doby.
const RPC_TIMEOUT: Duration = Duration::from_secs(5);
/// Ako často sa trvalé spojenie pýta na celý stav. Keď neodpovie, spojenie
/// sa berie ako stratené.
const HEARTBEAT: Duration = Duration::from_secs(30);
/// Najdlhšia pauza pred ďalším pokusom o spojenie.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Celý povel vrátane overenia musí skončiť do tejto doby.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(8);

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ShellyError {
    #[error("the address is not on the local network")]
    InvalidHost,
    #[error("the device cannot be reached")]
    Unreachable,
    #[error("local network discovery is unavailable")]
    DiscoveryUnavailable,
    #[error("the device requires a password")]
    AuthRequired,
    #[error("the device is not supported: {0}")]
    Unsupported(String),
    #[error("the device answered something unexpected")]
    Protocol,
    #[error("the device refused the call: {0}")]
    Refused(String),
    #[error("ledger error: {0}")]
    Ledger(String),
}

impl From<rusqlite::Error> for ShellyError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Ledger(error.to_string())
    }
}

impl From<serde_json::Error> for ShellyError {
    fn from(error: serde_json::Error) -> Self {
        Self::Ledger(error.to_string())
    }
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Adresa zariadenia musí byť v lokálnej sieti: súkromná alebo link-local IP
/// adresa, loopback, meno `.local` alebo meno bez domény, voliteľne s portom.
/// Genesis tak cez párovanie nesiahne na stroj na internete.
pub fn local_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || host.contains(['/', '?', '#', '@', ' ']) {
        return false;
    }
    let port_ok = |port: &str| port.is_empty() || port.parse::<u16>().is_ok();
    let name = if let Some(rest) = host.strip_prefix('[') {
        // IPv6 v hranatých zátvorkách, voliteľne s portom: `[fe80::1]:80`.
        let Some((address, after)) = rest.split_once(']') else {
            return false;
        };
        let port = match after.strip_prefix(':') {
            Some(port) if !port.is_empty() => port,
            Some(_) => return false,
            None if after.is_empty() => "",
            None => return false,
        };
        if !port_ok(port) {
            return false;
        }
        address
    } else if host.matches(':').count() == 1 {
        let (name, port) = host.split_once(':').unwrap_or((host, ""));
        if port.is_empty() || !port_ok(port) {
            return false;
        }
        name
    } else {
        host
    };
    if let Ok(address) = name.parse::<IpAddr>() {
        return match address {
            IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    let lower = name.to_ascii_lowercase();
    let labels_ok = lower.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    });
    labels_ok && (lower.ends_with(".local") || !lower.contains('.'))
}

/// Jedno spojenie JSON-RPC so zariadením.
struct Rpc {
    socket: Socket,
    src: String,
    next_id: u64,
}

impl Rpc {
    async fn connect(host: &str, src: &str) -> Result<Self, ShellyError> {
        let url = format!("ws://{host}/rpc");
        let (socket, _) = tokio::time::timeout(RPC_TIMEOUT, connect_async(&url))
            .await
            .map_err(|_| ShellyError::Unreachable)?
            .map_err(|_| ShellyError::Unreachable)?;
        Ok(Self {
            socket,
            src: src.to_owned(),
            next_id: 1,
        })
    }

    /// Pošle požiadavku a vráti jej `id`.
    async fn send(&mut self, method: &str, params: Value) -> Result<u64, ShellyError> {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({"id": id, "src": self.src, "method": method, "params": params});
        self.socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .map_err(|_| ShellyError::Unreachable)?;
        Ok(id)
    }

    /// Ďalší rámec JSON zo zariadenia.
    async fn next(&mut self) -> Result<Value, ShellyError> {
        loop {
            let frame = self
                .socket
                .next()
                .await
                .ok_or(ShellyError::Unreachable)?
                .map_err(|_| ShellyError::Unreachable)?;
            match frame {
                Message::Text(text) => {
                    return serde_json::from_str(&text).map_err(|_| ShellyError::Protocol)
                }
                Message::Close(_) => return Err(ShellyError::Unreachable),
                _ => {}
            }
        }
    }

    /// Odpoveď na požiadavku `id`. Notifikácie medzi tým sa vrátia v
    /// `notifications`, aby sa nestratili.
    async fn answer(
        &mut self,
        id: u64,
        notifications: &mut Vec<Value>,
    ) -> Result<Result<Value, ShellyError>, ShellyError> {
        loop {
            let frame = self.next().await?;
            if frame["id"].as_u64() == Some(id) {
                if let Some(error) = frame.get("error").filter(|error| !error.is_null()) {
                    let code = error["code"].as_i64().unwrap_or_default();
                    // 401: zariadenie chce heslo.
                    return Ok(Err(if code == 401 {
                        ShellyError::AuthRequired
                    } else {
                        ShellyError::Refused(format!("rpc_error_{}", code.unsigned_abs()))
                    }));
                }
                return Ok(Ok(frame["result"].clone()));
            }
            if frame.get("method").is_some() {
                notifications.push(frame);
            }
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, ShellyError> {
        let id = self.send(method, params).await?;
        let mut ignored = Vec::new();
        tokio::time::timeout(RPC_TIMEOUT, self.answer(id, &mut ignored))
            .await
            .map_err(|_| ShellyError::Unreachable)??
    }
}

/// Čo zariadenie povedalo pri párovaní.
#[derive(Clone, Debug, PartialEq)]
pub struct Probe {
    pub info: Value,
    pub status: Value,
}

/// Prečíta `Shelly.GetDeviceInfo` a `Shelly.GetStatus`. Nič nemení.
pub async fn probe(host: &str) -> Result<Probe, ShellyError> {
    if !local_host(host) {
        return Err(ShellyError::InvalidHost);
    }
    let mut rpc = Rpc::connect(host, "genesis-pair").await?;
    let info = rpc.call("Shelly.GetDeviceInfo", json!({})).await?;
    if info["auth_en"] == true {
        return Err(ShellyError::AuthRequired);
    }
    let status = rpc.call("Shelly.GetStatus", json!({})).await?;
    let _ = rpc.socket.close(None).await;
    Ok(Probe { info, status })
}

/// A service advertisement is only a pairing suggestion, never proof of a
/// supported device. `probe` still checks the device over RPC before pairing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiscoveryCandidate {
    pub host: String,
    pub service: String,
}

fn candidates(info: &ResolvedService) -> Vec<DiscoveryCandidate> {
    if info.ty_domain != "_shelly._tcp.local."
        || info.fullname.is_empty()
        || info.fullname.len() > 256
        || info.port == 0
    {
        return Vec::new();
    }
    let mut addresses: Vec<_> = info
        .get_addresses_v4()
        .into_iter()
        .filter(|address| local_host(&address.to_string()))
        .collect();
    addresses.sort();
    addresses
        .into_iter()
        .map(|address| DiscoveryCandidate {
            host: if info.port == 80 {
                address.to_string()
            } else {
                format!("{}:{}", address, info.port)
            },
            service: info.fullname.clone(),
        })
        .collect()
}

/// Browse only the Gen2+ Shelly service for five seconds. This does not pair,
/// write to the ledger, or send device commands.
pub fn discover_local() -> Result<Vec<DiscoveryCandidate>, ShellyError> {
    let daemon = ServiceDaemon::new().map_err(|_| ShellyError::DiscoveryUnavailable)?;
    let result = (|| {
        let receiver = daemon
            .browse("_shelly._tcp.local.")
            .map_err(|_| ShellyError::DiscoveryUnavailable)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut found_hosts = BTreeMap::new();
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match receiver.recv_timeout(remaining) {
                Ok(ServiceEvent::ServiceResolved(info)) => {
                    for found in candidates(&info) {
                        found_hosts.insert(found.host.clone(), found);
                        if found_hosts.len() >= 64 {
                            break;
                        }
                    }
                    if found_hosts.len() >= 64 {
                        break;
                    }
                }
                Ok(_) => {}
                Err(mdns_sd::RecvTimeoutError::Timeout) => break,
                Err(_) => return Err(ShellyError::DiscoveryUnavailable),
            }
        }
        Ok(found_hosts.into_values().collect())
    })();
    let _ = daemon.shutdown();
    result
}

/// Spárované zariadenie Shelly.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Paired {
    pub shelly_id: String,
    pub host: String,
    pub model: String,
    pub app: String,
    pub generation: u64,
    pub firmware: String,
    pub name: Option<String>,
    /// Výstupy (`switch:<n>`), z ktorých sa stali zariadenia Genesis.
    pub switches: Vec<u64>,
    pub paired_at: String,
    pub paired_by: String,
}

fn valid_shelly_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Výstupy `switch:<n>` v stave zariadenia.
fn switch_ids(status: &Value) -> Vec<u64> {
    let mut ids: Vec<u64> = status
        .as_object()
        .map(|components| {
            components
                .keys()
                .filter_map(|key| key.strip_prefix("switch:")?.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    ids.sort_unstable();
    ids
}

/// Zapamätá si zariadenie. Rovnaké `id` z inej adresy adresu aktualizuje: DHCP
/// mohol zariadeniu dať novú.
pub fn pair(
    ledger: &Ledger,
    household_id: &str,
    host: &str,
    probe: &Probe,
    paired_by: &str,
    now: DateTime<Utc>,
) -> Result<Paired, ShellyError> {
    let info = &probe.info;
    let shelly_id = info["id"]
        .as_str()
        .filter(|id| valid_shelly_id(id))
        .ok_or(ShellyError::Protocol)?;
    let generation = info["gen"].as_u64().unwrap_or(0);
    if generation < 2 {
        return Err(ShellyError::Unsupported("generation_1".to_owned()));
    }
    let switches = switch_ids(&probe.status);
    if switches.is_empty() {
        return Err(ShellyError::Unsupported("no_switch_output".to_owned()));
    }
    let text = |key: &str| info[key].as_str().unwrap_or_default().to_owned();
    let paired = Paired {
        shelly_id: shelly_id.to_owned(),
        host: host.to_owned(),
        model: text("model"),
        app: text("app"),
        generation,
        firmware: text("ver"),
        name: info["name"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned),
        switches,
        paired_at: stamp(now),
        paired_by: paired_by.to_owned(),
    };
    ledger.connection().execute(
        "INSERT INTO shelly_devices
           (shelly_id, household_id, host, model, app, generation, firmware, name,
            switches_json, paired_at, paired_by)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(shelly_id) DO UPDATE SET
           host = excluded.host, model = excluded.model, app = excluded.app,
           generation = excluded.generation, firmware = excluded.firmware,
           name = excluded.name, switches_json = excluded.switches_json
         WHERE shelly_devices.household_id = excluded.household_id",
        params![
            paired.shelly_id,
            household_id,
            paired.host,
            paired.model,
            paired.app,
            paired.generation as i64,
            paired.firmware,
            paired.name,
            serde_json::to_string(&paired.switches)?,
            paired.paired_at,
            paired.paired_by
        ],
    )?;
    find(ledger, household_id, &paired.shelly_id)?.ok_or(ShellyError::Protocol)
}

fn paired_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Paired, String)> {
    Ok((
        Paired {
            shelly_id: row.get(0)?,
            host: row.get(1)?,
            model: row.get(2)?,
            app: row.get(3)?,
            generation: row.get::<_, i64>(4)? as u64,
            firmware: row.get(5)?,
            name: row.get(6)?,
            switches: Vec::new(),
            paired_at: row.get(8)?,
            paired_by: row.get(9)?,
        },
        row.get(7)?,
    ))
}

const COLUMNS: &str = "shelly_id, host, model, app, generation, firmware, name, switches_json, \
     paired_at, paired_by";

fn with_switches((mut paired, switches): (Paired, String)) -> Result<Paired, ShellyError> {
    paired.switches = serde_json::from_str(&switches)?;
    Ok(paired)
}

/// Spárované zariadenia domácnosti.
pub fn paired(ledger: &Ledger, household_id: &str) -> Result<Vec<Paired>, ShellyError> {
    let mut statement = ledger.connection().prepare(&format!(
        "SELECT {COLUMNS} FROM shelly_devices WHERE household_id = ?1 ORDER BY shelly_id"
    ))?;
    let rows = statement
        .query_map([household_id], paired_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().map(with_switches).collect()
}

pub fn find(
    ledger: &Ledger,
    household_id: &str,
    shelly_id: &str,
) -> Result<Option<Paired>, ShellyError> {
    let row = ledger
        .connection()
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM shelly_devices WHERE household_id = ?1 AND shelly_id = ?2"
            ),
            params![household_id, shelly_id],
            paired_from_row,
        )
        .optional()?;
    row.map(with_switches).transpose()
}

/// Zabudne zariadenie. `false`, keď spárované nebolo.
pub fn unpair(ledger: &Ledger, household_id: &str, shelly_id: &str) -> Result<bool, ShellyError> {
    Ok(ledger.connection().execute(
        "DELETE FROM shelly_devices WHERE household_id = ?1 AND shelly_id = ?2",
        params![household_id, shelly_id],
    )? == 1)
}

/// `device_id` výstupu v Genesis.
pub fn device_id(shelly_id: &str, switch: u64) -> String {
    format!("{DEVICE_PREFIX}{shelly_id}:switch:{switch}")
}

/// Zariadenie Shelly a číslo výstupu z `provider_device_ref`.
pub fn reference(device: &Device) -> Option<(&str, u64)> {
    let (shelly_id, switch) = device.provider_device_ref.split_once(":switch:")?;
    Some((shelly_id, switch.parse().ok()?))
}

fn device_name(paired: &Paired, switch: u64) -> String {
    let base = paired
        .name
        .clone()
        .unwrap_or_else(|| format!("Shelly {}", paired.app));
    if paired.switches.len() > 1 {
        format!("{base} – výstup {}", switch + 1)
    } else {
        base
    }
}

/// Zariadenia Genesis z celého alebo zlúčeného stavu. Výstup, ktorý v stave
/// chýba alebo nemá `output`, má neznámy stav.
pub fn devices_from_status(paired: &Paired, status: &Value, source: StateSource) -> Vec<Device> {
    let received_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    paired
        .switches
        .iter()
        .map(|switch| {
            let power = status[format!("switch:{switch}")]["output"].as_bool();
            Device {
                device_id: device_id(&paired.shelly_id, *switch),
                provider: PROVIDER,
                provider_device_ref: format!("{}:switch:{switch}", paired.shelly_id),
                name: device_name(paired, *switch),
                capability_id: "power",
                capability_type: "switch",
                writable: true,
                power,
                observed_at: power.map(|_| received_at.clone()),
                received_at: received_at.clone(),
                state_source: source.clone(),
                availability: if power.is_some() {
                    Availability::Online
                } else {
                    Availability::Unknown
                },
            }
        })
        .collect()
}

/// Zariadenia Genesis bez spojenia: stav nie je známy.
pub fn offline_devices(paired: &Paired) -> Vec<Device> {
    devices_from_status(paired, &Value::Null, StateSource::DeviceSnapshot)
        .into_iter()
        .map(|mut device| {
            device.availability = Availability::Offline;
            device
        })
        .collect()
}

/// Zlúči čiastočný stav z `NotifyStatus` do celého stavu.
fn merge(status: &mut Value, update: &Value) {
    let (Some(target), Some(changes)) = (status.as_object_mut(), update.as_object()) else {
        return;
    };
    for (key, value) in changes {
        if key == "ts" {
            continue;
        }
        match (target.get_mut(key), value) {
            (Some(existing @ Value::Object(_)), Value::Object(_)) => merge(existing, value),
            _ => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Zdravie spojenia so zariadením.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Health {
    pub connected: bool,
    pub last_seen_at: Option<String>,
    /// `unreachable`, `auth_required`, `protocol` alebo `refused`.
    pub last_error: Option<&'static str>,
    pub reconnects: u64,
}

fn error_code(error: &ShellyError) -> &'static str {
    match error {
        ShellyError::AuthRequired => "auth_required",
        ShellyError::Protocol => "protocol",
        ShellyError::Refused(_) => "refused",
        _ => "unreachable",
    }
}

/// Trvalé spojenia so spárovanými zariadeniami.
#[derive(Clone, Default)]
pub struct Adapter {
    sessions: Arc<Mutex<BTreeMap<String, JoinHandle<()>>>>,
    health: Arc<RwLock<BTreeMap<String, Health>>>,
}

impl Adapter {
    /// Spustí (alebo reštartuje) spojenie so zariadením.
    pub async fn start(&self, paired: Paired, inventory: Inventory) {
        let shelly_id = paired.shelly_id.clone();
        inventory
            .put_devices(
                &format!("{DEVICE_PREFIX}{shelly_id}:"),
                offline_devices(&paired),
            )
            .await;
        let health = Arc::clone(&self.health);
        let handle = tokio::spawn(session(paired, inventory, health));
        if let Some(previous) = self.sessions.lock().await.insert(shelly_id, handle) {
            previous.abort();
        }
    }

    /// Ukončí spojenie a odoberie zariadenia z inventára.
    pub async fn stop(&self, shelly_id: &str, inventory: &Inventory) {
        if let Some(handle) = self.sessions.lock().await.remove(shelly_id) {
            handle.abort();
        }
        self.health.write().await.remove(shelly_id);
        inventory
            .put_devices(&format!("{DEVICE_PREFIX}{shelly_id}:"), Vec::new())
            .await;
    }

    pub async fn health(&self, shelly_id: &str) -> Health {
        self.health
            .read()
            .await
            .get(shelly_id)
            .cloned()
            .unwrap_or_default()
    }
}

async fn session(
    paired: Paired,
    inventory: Inventory,
    health: Arc<RwLock<BTreeMap<String, Health>>>,
) {
    let prefix = format!("{DEVICE_PREFIX}{}:", paired.shelly_id);
    let mut backoff = Duration::from_secs(1);
    loop {
        let result = session_once(&paired, &inventory, &health, &prefix, &mut backoff).await;
        inventory
            .put_devices(&prefix, offline_devices(&paired))
            .await;
        {
            let mut health = health.write().await;
            let entry = health.entry(paired.shelly_id.clone()).or_default();
            entry.connected = false;
            entry.last_error = Some(error_code(
                &result.err().unwrap_or(ShellyError::Unreachable),
            ));
            entry.reconnects += 1;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn session_once(
    paired: &Paired,
    inventory: &Inventory,
    health: &RwLock<BTreeMap<String, Health>>,
    prefix: &str,
    backoff: &mut Duration,
) -> Result<(), ShellyError> {
    let mut rpc = Rpc::connect(&paired.host, "genesis-events").await?;
    let mut status = rpc.call("Shelly.GetStatus", json!({})).await?;
    let seen = |health: &mut BTreeMap<String, Health>| {
        let entry = health.entry(paired.shelly_id.clone()).or_default();
        entry.connected = true;
        entry.last_error = None;
        entry.last_seen_at = Some(stamp(Utc::now()));
    };
    seen(&mut *health.write().await);
    *backoff = Duration::from_secs(1);
    inventory
        .put_devices(
            prefix,
            devices_from_status(paired, &status, StateSource::DeviceSnapshot),
        )
        .await;
    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    heartbeat.tick().await;
    // Otázka na celý stav, na ktorú ešte neprišla odpoveď, a dokedy musí prísť.
    let mut pending: Option<(u64, tokio::time::Instant)> = None;
    loop {
        let deadline = pending.map(|(_, deadline)| deadline);
        tokio::select! {
            _ = heartbeat.tick(), if pending.is_none() => {
                let id = rpc.send("Shelly.GetStatus", json!({})).await?;
                pending = Some((id, tokio::time::Instant::now() + RPC_TIMEOUT));
            }
            _ = async { tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)).await }, if deadline.is_some() => {
                // Zariadenie neodpovedá, hoci spojenie sa nezavrelo, napríklad
                // po vypnutí napájania.
                return Err(ShellyError::Unreachable);
            }
            frame = rpc.next() => {
                let frame = frame?;
                let source = if pending.is_some_and(|(id, _)| frame["id"].as_u64() == Some(id)) {
                    pending = None;
                    if let Some(result) = frame.get("result").filter(|result| result.is_object()) {
                        status = result.clone();
                    }
                    StateSource::DeviceSnapshot
                } else if matches!(frame["method"].as_str(), Some("NotifyStatus" | "NotifyFullStatus")) {
                    if frame["method"] == "NotifyFullStatus" {
                        status = frame["params"].clone();
                    } else {
                        merge(&mut status, &frame["params"]);
                    }
                    StateSource::DeviceEvent
                } else {
                    continue;
                };
                seen(&mut *health.write().await);
                inventory
                    .put_devices(prefix, devices_from_status(paired, &status, source))
                    .await;
            }
        }
    }
}

fn evidence(kind: EvidenceKind, reference: String) -> Evidence {
    Evidence {
        kind,
        reference,
        at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    }
}

enum CommandError {
    BeforeSend,
    AfterSend,
    Rejected,
}

/// Vykoná povel na výstupe Shelly. Ledger už povel prijal (`accepted`).
///
/// * Spojenie sa nepodarí: `failed` s `device_unreachable`. Nič neodišlo.
/// * Zariadenie volanie odmietne: `failed` s `provider_rejected`.
/// * Odpoveď na `Switch.Set`: `provider_confirmed`.
/// * Nové čítanie má požadovanú hodnotu a zdroj `WS_in`: `device_confirmed`.
/// * Inak, aj pri vypršaní času: `unknown` s `result_unverified`.
pub async fn execute(
    host: &str,
    device: &Device,
    desired: bool,
    ledger: &mut Ledger,
    command_id: &str,
    actor: Actor,
) -> Result<Snapshot, LedgerError> {
    let result = tokio::time::timeout(
        COMMAND_TIMEOUT,
        run_command(host, device, desired, ledger, command_id, &actor),
    )
    .await;
    let current = ledger.get(command_id)?.ok_or(LedgerError::NotFound)?;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(CommandError::BeforeSend)) => {
            ledger.transition(
                command_id,
                Status::Failed,
                actor,
                None,
                Some("device_unreachable".into()),
            )?;
        }
        Ok(Err(CommandError::Rejected)) => {
            ledger.transition(
                command_id,
                Status::Failed,
                actor,
                None,
                Some("provider_rejected".into()),
            )?;
        }
        Ok(Err(CommandError::AfterSend)) | Err(_) => {
            if current.status != Status::DeviceConfirmed {
                ledger.transition(
                    command_id,
                    Status::Unknown,
                    actor,
                    None,
                    Some("result_unverified".into()),
                )?;
            }
        }
    }
    ledger.get(command_id)?.ok_or(LedgerError::NotFound)
}

async fn run_command(
    host: &str,
    device: &Device,
    desired: bool,
    ledger: &mut Ledger,
    command_id: &str,
    actor: &Actor,
) -> Result<(), CommandError> {
    let (shelly_id, switch) = reference(device).ok_or(CommandError::BeforeSend)?;
    let mut rpc = Rpc::connect(host, "genesis-command")
        .await
        .map_err(|_| CommandError::BeforeSend)?;
    let id = rpc
        .send("Switch.Set", json!({"id": switch, "on": desired}))
        .await
        .map_err(|_| CommandError::BeforeSend)?;
    ledger
        .transition(command_id, Status::Sent, actor.clone(), None, None)
        .map_err(|_| CommandError::AfterSend)?;
    let mut notifications = Vec::new();
    match rpc.answer(id, &mut notifications).await {
        Err(_) => return Err(CommandError::AfterSend),
        Ok(Err(_)) => return Err(CommandError::Rejected),
        Ok(Ok(_)) => {}
    }
    let reference = format!("shelly:{shelly_id}:switch:{switch}:rpc:{id}");
    ledger
        .transition(
            command_id,
            Status::ProviderConfirmed,
            actor.clone(),
            Some(evidence(EvidenceKind::ProviderAck, reference.clone())),
            None,
        )
        .map_err(|_| CommandError::AfterSend)?;
    // Nové čítanie toho istého výstupu. Zdroj `WS_in` hovorí, že poslednú
    // zmenu urobil povel cez RPC, nie tlačidlo ani časovač.
    let status = rpc
        .call("Switch.GetStatus", json!({"id": switch}))
        .await
        .map_err(|_| CommandError::AfterSend)?;
    if status["output"].as_bool() == Some(desired) && status["source"] == "WS_in" {
        ledger
            .transition(
                command_id,
                Status::DeviceConfirmed,
                actor.clone(),
                Some(evidence(
                    EvidenceKind::DeviceObservation,
                    format!("{reference}:status"),
                )),
                None,
            )
            .map_err(|_| CommandError::AfterSend)?;
        let _ = rpc.socket.close(None).await;
        return Ok(());
    }
    Err(CommandError::AfterSend)
}

/// Falošné zariadenie Shelly Gen2 pre testy: JSON-RPC cez WebSocket, ako ho
/// opisuje verejná dokumentácia Shelly. Skutočné zariadenie ho nenahrádza.
#[cfg(test)]
pub(crate) mod fake {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex as StdMutex};

    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use tokio::sync::mpsc;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    /// Čo falošné zariadenie urobí s ďalším `Switch.Set`.
    #[derive(Clone, Copy, Debug)]
    pub enum SetReply {
        Confirm,
        /// Odpovie chybou RPC.
        Reject,
        /// Vykoná, ale nové čítanie ukáže zdroj `button`, akoby niekto stlačil
        /// tlačidlo.
        ForeignSource,
        /// Nevykoná a neodpovie.
        Silent,
    }

    #[derive(Clone)]
    pub struct FakeShelly {
        pub host: String,
        pub info: Arc<StdMutex<Value>>,
        outputs: Arc<StdMutex<BTreeMap<u64, (bool, String)>>>,
        pub replies: Arc<StdMutex<Vec<SetReply>>>,
        pub sets: Arc<StdMutex<Vec<(u64, bool)>>>,
        listeners: Arc<StdMutex<Vec<mpsc::UnboundedSender<Value>>>>,
        stop: Arc<StdMutex<bool>>,
    }

    impl FakeShelly {
        pub async fn start(id: &str, switches: &[bool]) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let fake = FakeShelly {
                host: listener.local_addr().unwrap().to_string(),
                info: Arc::new(StdMutex::new(json!({
                    "name": null, "id": id, "mac": "A8032AB12345", "slot": 1,
                    "model": "SNSW-102P16EU", "gen": 2, "fw_id": "20231107-164738/1.0.8-g8c7bb8d",
                    "ver": "1.0.8", "app": "Plus2PM", "auth_en": false, "auth_domain": null
                }))),
                outputs: Arc::new(StdMutex::new(
                    switches
                        .iter()
                        .enumerate()
                        .map(|(index, on)| (index as u64, (*on, "init".to_owned())))
                        .collect(),
                )),
                replies: Arc::default(),
                sets: Arc::default(),
                listeners: Arc::default(),
                stop: Arc::default(),
            };
            let server = fake.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    if *server.stop.lock().unwrap() {
                        drop(stream);
                        continue;
                    }
                    tokio::spawn(server.clone().serve(stream));
                }
            });
            fake
        }

        pub fn output(&self, switch: u64) -> bool {
            self.outputs.lock().unwrap()[&switch].0
        }

        fn switch_status(&self, switch: u64) -> Value {
            let (on, source) = self.outputs.lock().unwrap()[&switch].clone();
            json!({"id": switch, "source": source, "output": on, "apower": if on { 1200.0 } else { 0.0 },
                   "aenergy": {"total": 1234.5}})
        }

        fn status(&self) -> Value {
            let ids: Vec<u64> = self.outputs.lock().unwrap().keys().copied().collect();
            let mut status = json!({"sys": {"uptime": 100}, "wifi": {"rssi": -60}});
            for id in ids {
                status[format!("switch:{id}")] = self.switch_status(id);
            }
            status
        }

        fn notify(&self, switch: u64) {
            let (on, source) = self.outputs.lock().unwrap()[&switch].clone();
            let frame = json!({
                "src": self.info.lock().unwrap()["id"], "dst": "genesis-events",
                "method": "NotifyStatus",
                "params": {"ts": 1_700_000_000.5, format!("switch:{switch}"): {"id": switch, "output": on, "source": source}}
            });
            self.listeners
                .lock()
                .unwrap()
                .retain(|listener| listener.send(frame.clone()).is_ok());
        }

        /// Niekto stlačil tlačidlo na zariadení.
        pub fn press(&self, switch: u64, on: bool) {
            self.outputs
                .lock()
                .unwrap()
                .insert(switch, (on, "button".to_owned()));
            self.notify(switch);
        }

        /// Zariadenie zmizne zo siete: spojenia sa zavrú a nové sa neprijmú.
        pub fn unplug(&self) {
            *self.stop.lock().unwrap() = true;
            self.listeners.lock().unwrap().clear();
        }

        async fn serve(self, stream: tokio::net::TcpStream) {
            let Ok(mut socket) = accept_async(stream).await else {
                return;
            };
            let (sender, mut notifications) = mpsc::unbounded_channel();
            self.listeners.lock().unwrap().push(sender);
            loop {
                tokio::select! {
                    pushed = notifications.recv() => {
                        let Some(frame) = pushed else { return };
                        if socket.send(Message::Text(frame.to_string().into())).await.is_err() {
                            return;
                        }
                    }
                    frame = socket.next() => {
                        let Some(Ok(frame)) = frame else { return };
                        if *self.stop.lock().unwrap() {
                            return;
                        }
                        let Ok(request) = serde_json::from_str::<Value>(frame.to_text().unwrap_or("")) else {
                            continue;
                        };
                        let id = request["id"].clone();
                        let params = &request["params"];
                        let result = match request["method"].as_str() {
                            Some("Shelly.GetDeviceInfo") => Ok(self.info.lock().unwrap().clone()),
                            Some("Shelly.GetStatus") => Ok(self.status()),
                            Some("Switch.GetStatus") => Ok(self.switch_status(params["id"].as_u64().unwrap_or(0))),
                            Some("Switch.Set") => {
                                let switch = params["id"].as_u64().unwrap_or(0);
                                let on = params["on"].as_bool().unwrap_or(false);
                                self.sets.lock().unwrap().push((switch, on));
                                let reply = {
                                    let mut replies = self.replies.lock().unwrap();
                                    if replies.is_empty() { SetReply::Confirm } else { replies.remove(0) }
                                };
                                match reply {
                                    SetReply::Silent => continue,
                                    SetReply::Reject => Err(json!({"code": -103, "message": "Invalid argument"})),
                                    SetReply::Confirm | SetReply::ForeignSource => {
                                        let was_on = self.output(switch);
                                        let source = if matches!(reply, SetReply::Confirm) { "WS_in" } else { "button" };
                                        self.outputs.lock().unwrap().insert(switch, (on, source.to_owned()));
                                        self.notify(switch);
                                        Ok(json!({"was_on": was_on}))
                                    }
                                }
                            }
                            _ => Err(json!({"code": 404, "message": "No handler"})),
                        };
                        let mut reply = json!({"id": id, "src": self.info.lock().unwrap()["id"], "dst": request["src"]});
                        match result {
                            Ok(result) => reply["result"] = result,
                            Err(error) => reply["error"] = error,
                        }
                        if socket.send(Message::Text(reply.to_string().into())).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeShelly, SetReply};
    use super::*;
    use crate::ledger::{ActorType, CommandRequest};

    #[test]
    fn discovery_only_suggests_local_gen2_service_addresses() {
        use mdns_sd::{ScopedIp, ServiceInfo};
        use std::collections::HashSet;

        let mut service = ServiceInfo::new(
            "_shelly._tcp.local.",
            "Plus Plug",
            "plus-plug.local.",
            "192.168.1.40,8.8.8.8",
            80,
            &[] as &[(&str, &str)],
        )
        .unwrap()
        .as_resolved_service();
        assert_eq!(
            candidates(&service),
            vec![DiscoveryCandidate {
                host: "192.168.1.40".to_owned(),
                service: service.fullname.clone(),
            }]
        );
        service.addresses = HashSet::from([ScopedIp::from("8.8.8.8".parse::<IpAddr>().unwrap())]);
        assert!(candidates(&service).is_empty());
        service.addresses = HashSet::from([ScopedIp::from("10.0.0.5".parse::<IpAddr>().unwrap())]);
        service.ty_domain = "_http._tcp.local.".to_owned();
        assert!(candidates(&service).is_empty());
    }

    const HOME: &str = "pilot-home";

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-07T18:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn only_local_addresses_can_be_paired() {
        for host in [
            "192.168.1.20",
            "10.0.0.5:80",
            "172.16.4.1",
            "169.254.10.10",
            "127.0.0.1:8080",
            "shellyplus2pm-a8032ab12345.local",
            "shellyplus2pm-a8032ab12345",
            "[fe80::1]:80",
            "[fd12::1]",
        ] {
            assert!(local_host(host), "{host}");
        }
        for host in [
            "",
            "8.8.8.8",
            "example.com",
            "192.168.1.20/rpc",
            "user@192.168.1.20",
            "192.168.1.20:99999",
            "[2001:db8::1]",
            "evil.local.example.com",
        ] {
            assert!(!local_host(host), "{host}");
        }
    }

    #[tokio::test]
    async fn a_gen2_device_without_a_password_pairs_with_every_output() {
        let fake = FakeShelly::start("shellyplus2pm-a8032ab12345", &[false, true]).await;
        let ledger = Ledger::open(":memory:").unwrap();
        let probe = probe(&fake.host).await.unwrap();
        let paired = pair(&ledger, HOME, &fake.host, &probe, "owner", now()).unwrap();
        assert_eq!(paired.switches, [0, 1]);
        assert_eq!(paired.generation, 2);
        assert_eq!(paired.app, "Plus2PM");
        assert_eq!(
            paired,
            find(&ledger, HOME, "shellyplus2pm-a8032ab12345")
                .unwrap()
                .unwrap()
        );

        let devices = devices_from_status(&paired, &probe.status, StateSource::DeviceSnapshot);
        let summary: Vec<_> = devices
            .iter()
            .map(|device| {
                (
                    device.device_id.as_str(),
                    device.name.as_str(),
                    device.power,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "shelly:shellyplus2pm-a8032ab12345:switch:0",
                    "Shelly Plus2PM – výstup 1",
                    Some(false)
                ),
                (
                    "shelly:shellyplus2pm-a8032ab12345:switch:1",
                    "Shelly Plus2PM – výstup 2",
                    Some(true)
                ),
            ]
        );
        assert_eq!(
            reference(&devices[1]),
            Some(("shellyplus2pm-a8032ab12345", 1))
        );

        // Nová adresa toho istého zariadenia adresu iba aktualizuje.
        let moved = pair(&ledger, HOME, "192.168.1.77", &probe, "owner", now()).unwrap();
        assert_eq!(moved.host, "192.168.1.77");
        assert_eq!(super::paired(&ledger, HOME).unwrap().len(), 1);
        assert!(unpair(&ledger, HOME, "shellyplus2pm-a8032ab12345").unwrap());
        assert!(!unpair(&ledger, HOME, "shellyplus2pm-a8032ab12345").unwrap());
    }

    #[tokio::test]
    async fn a_device_with_a_password_an_old_generation_or_no_output_is_refused() {
        let fake = FakeShelly::start("shellyplus1-1", &[false]).await;
        fake.info.lock().unwrap()["auth_en"] = json!(true);
        assert_eq!(probe(&fake.host).await, Err(ShellyError::AuthRequired));

        let ledger = Ledger::open(":memory:").unwrap();
        let old = Probe {
            info: json!({"id": "shelly1-1", "gen": 1}),
            status: json!({"switch:0": {"output": true}}),
        };
        assert_eq!(
            pair(&ledger, HOME, "192.168.1.5", &old, "owner", now()),
            Err(ShellyError::Unsupported("generation_1".to_owned()))
        );
        let sensor = Probe {
            info: json!({"id": "shellyhtg3-1", "gen": 3}),
            status: json!({"temperature:0": {"tC": 21.5}}),
        };
        assert_eq!(
            pair(&ledger, HOME, "192.168.1.6", &sensor, "owner", now()),
            Err(ShellyError::Unsupported("no_switch_output".to_owned()))
        );
        assert_eq!(probe("8.8.8.8").await, Err(ShellyError::InvalidHost));
        assert_eq!(probe("127.0.0.1:1").await, Err(ShellyError::Unreachable));
    }

    fn command(ledger: &mut Ledger, device_id: &str, n: u32) -> String {
        let command_id = format!("cmd:{n}");
        ledger
            .accept(CommandRequest {
                household_id: HOME.to_owned(),
                command_id: command_id.clone(),
                device_id: device_id.to_owned(),
                capability_id: "power".to_owned(),
                value: Value::Bool(true),
                actor: Actor {
                    actor_type: ActorType::User,
                    actor_id: "owner".to_owned(),
                },
                idempotency_key: format!("key-{n}"),
                correlation_id: format!("corr-{n}"),
            })
            .unwrap();
        command_id
    }

    fn actor() -> Actor {
        Actor {
            actor_type: ActorType::User,
            actor_id: "owner".to_owned(),
        }
    }

    #[tokio::test]
    async fn a_command_is_device_confirmed_only_by_its_own_readback() {
        let fake = FakeShelly::start("shellyplus1pm-1", &[false]).await;
        let mut ledger = Ledger::open(":memory:").unwrap();
        let probe = probe(&fake.host).await.unwrap();
        let paired = pair(&ledger, HOME, &fake.host, &probe, "owner", now()).unwrap();
        let device =
            devices_from_status(&paired, &probe.status, StateSource::DeviceSnapshot).remove(0);

        let id = command(&mut ledger, &device.device_id, 1);
        let done = execute(&fake.host, &device, true, &mut ledger, &id, actor())
            .await
            .unwrap();
        assert_eq!(done.status, Status::DeviceConfirmed);
        assert_eq!(done.confirmation_level, "device");
        assert!(fake.output(0));
        let events: Vec<_> = ledger
            .events(&id)
            .unwrap()
            .into_iter()
            .map(|event| event.status)
            .collect();
        assert_eq!(
            events,
            [
                Status::Accepted,
                Status::Sent,
                Status::ProviderConfirmed,
                Status::DeviceConfirmed
            ]
        );

        // Zariadenie vykonalo, ale posledná zmena je z tlačidla: nie je to
        // dôkaz o tomto povele.
        fake.replies.lock().unwrap().push(SetReply::ForeignSource);
        let id = command(&mut ledger, &device.device_id, 2);
        let done = execute(&fake.host, &device, true, &mut ledger, &id, actor())
            .await
            .unwrap();
        assert_eq!(done.status, Status::Unknown);
        assert_eq!(done.reason.as_deref(), Some("result_unverified"));
        assert_eq!(done.confirmation_level, "provider");

        fake.replies.lock().unwrap().push(SetReply::Reject);
        let id = command(&mut ledger, &device.device_id, 3);
        let done = execute(&fake.host, &device, true, &mut ledger, &id, actor())
            .await
            .unwrap();
        assert_eq!(done.status, Status::Failed);
        assert_eq!(done.reason.as_deref(), Some("provider_rejected"));

        let id = command(&mut ledger, &device.device_id, 4);
        let done = execute("127.0.0.1:1", &device, true, &mut ledger, &id, actor())
            .await
            .unwrap();
        assert_eq!(done.status, Status::Failed);
        assert_eq!(done.reason.as_deref(), Some("device_unreachable"));
    }

    /// Trvá `COMMAND_TIMEOUT` (8 s) skutočného času: odpoveď nepríde nikdy.
    #[tokio::test]
    async fn a_command_without_an_answer_is_unknown_not_a_success() {
        let fake = FakeShelly::start("shellyplus1pm-2", &[false]).await;
        let mut ledger = Ledger::open(":memory:").unwrap();
        let probe = probe(&fake.host).await.unwrap();
        let paired = pair(&ledger, HOME, &fake.host, &probe, "owner", now()).unwrap();
        let device =
            devices_from_status(&paired, &probe.status, StateSource::DeviceSnapshot).remove(0);
        fake.replies.lock().unwrap().push(SetReply::Silent);
        let id = command(&mut ledger, &device.device_id, 1);
        let done = execute(&fake.host, &device, true, &mut ledger, &id, actor())
            .await
            .unwrap();
        assert_eq!(done.status, Status::Unknown);
        assert_eq!(done.reason.as_deref(), Some("result_unverified"));
        assert_eq!(done.confirmation_level, "none");
    }

    async fn wait_for(
        inventory: &Inventory,
        device_id: &str,
        check: impl Fn(&Device) -> bool,
    ) -> Device {
        for _ in 0..200 {
            if let Some(device) = inventory
                .devices()
                .await
                .into_iter()
                .find(|device| device.device_id == device_id)
                .filter(|device| check(device))
            {
                return device;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{device_id} never reached the expected state");
    }

    #[tokio::test]
    async fn the_session_follows_device_events_and_admits_when_the_device_is_gone() {
        let fake = FakeShelly::start("shellyplus1pm-3", &[false]).await;
        let ledger = Ledger::open(":memory:").unwrap();
        let probe = probe(&fake.host).await.unwrap();
        let paired = pair(&ledger, HOME, &fake.host, &probe, "owner", now()).unwrap();
        let inventory = Inventory::new();
        let adapter = Adapter::default();
        let id = device_id("shellyplus1pm-3", 0);
        adapter.start(paired, inventory.clone()).await;

        let online = wait_for(&inventory, &id, |device| {
            device.availability == Availability::Online
        })
        .await;
        assert_eq!(online.power, Some(false));
        assert_eq!(online.state_source, StateSource::DeviceSnapshot);
        assert!(adapter.health("shellyplus1pm-3").await.connected);

        // Tlačidlo na zariadení: Genesis to vie z udalosti, nie z čítania.
        fake.press(0, true);
        let pressed = wait_for(&inventory, &id, |device| device.power == Some(true)).await;
        assert_eq!(pressed.state_source, StateSource::DeviceEvent);

        // Zariadenie zmizne: stav nie je posledný známy, ale offline.
        fake.unplug();
        let gone = wait_for(&inventory, &id, |device| {
            device.availability == Availability::Offline
        })
        .await;
        assert_eq!(gone.power, None);
        let health = adapter.health("shellyplus1pm-3").await;
        assert!(!health.connected);
        assert_eq!(health.last_error, Some("unreachable"));

        adapter.stop("shellyplus1pm-3", &inventory).await;
        assert!(inventory.devices().await.is_empty());
    }

    #[test]
    fn a_partial_status_merges_into_the_full_one() {
        let mut status =
            json!({"switch:0": {"id": 0, "output": false, "apower": 0.0}, "sys": {"uptime": 1}});
        merge(
            &mut status,
            &json!({"ts": 1.0, "switch:0": {"id": 0, "output": true, "source": "button"}}),
        );
        assert_eq!(status["switch:0"]["output"], true);
        assert_eq!(status["switch:0"]["apower"], 0.0);
        assert_eq!(status["sys"]["uptime"], 1);
        assert!(status.get("ts").is_none());
    }
}
