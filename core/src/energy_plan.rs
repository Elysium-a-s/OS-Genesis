//! ELYSIUM-497, krok 2: tarifa a náhľad energetického plánu.
//!
//! Plán je **iba náhľad**. Nič nezapína ani nevypína. Ukáže, v ktorých
//! hodinách by zariadenie bežalo najlacnejšie, koľko by to stálo a koľko by sa
//! ušetrilo oproti tomu, ako zariadenie bežalo naposledy, a pri každom čísle
//! povie, nakoľko mu veriť.
//!
//! Tri pravidlá, ktoré platia vždy:
//!
//! * citlivé zariadenie (`GENESIS_SENSITIVE_DEVICES`) sa do plánu nedostane,
//!   ani keď ho vlastník vyberie, a odpoveď povie prečo,
//! * zariadenie bez merania sa neplánuje: úspora bez merania by bol sľub, ktorý
//!   sa nedá vyhodnotiť,
//! * úspora sa počíta na tej istej energii, iba v iných hodinách. Plán
//!   nesľubuje, že zariadenie spotrebuje menej.
//!
//! Ceny zadáva vlastník ako hodinové pásma v miestnom čase domácnosti. Genesis
//! ich nesťahuje z cudzej služby. Časové pásmo berie z konfigurácie HA, takže
//! letný a zimný čas posúvajú hodiny správne.

use chrono::{
    DateTime, Datelike, Duration, LocalResult, NaiveDate, SecondsFormat, TimeZone, Timelike, Utc,
};
use chrono_tz::Tz;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::{
    energy::{self, MAX_GAP_SECONDS},
    ha::{Device, EnergyKind, EnergyReading, RegistrySnapshot},
    ledger::{Ledger, LedgerError},
};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS energy_tariff (
       household_id TEXT PRIMARY KEY,
       tariff_json TEXT NOT NULL,
       updated_at TEXT NOT NULL,
       updated_by TEXT NOT NULL
     );";

/// Výkon, od ktorého sa zariadenie berie ako bežiace.
const RUNNING_THRESHOLD_W: f64 = 10.0;
/// Koľko bežiacich vzoriek treba, aby sa výkon za behu bral ako zmeraný.
const MIN_RUNNING_SAMPLES: usize = 12;
const MAX_DEVICES: usize = 20;
const MAX_PERIODS: usize = 24;
const MAX_PRICE: f64 = 10.0;
/// Náhľad ukazuje najbližších 24 hodín.
const HORIZON_HOURS: i64 = 24;
/// Koľko plánovacích dní dopredu musí mať zariadenie dosť hodín s cenou.
/// Tarifa sa môže líšiť podľa dňa a plán, ktorý by v niektorý deň nemal kedy
/// bežať, by zariadenie v ten deň nezapol vôbec.
const PLAN_DAYS_CHECKED: i64 = 7;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum PlanError {
    #[error("ledger error: {0}")]
    Ledger(String),
    #[error("invalid tariff: {0}")]
    InvalidTariff(String),
    #[error("invalid plan request: {0}")]
    InvalidRequest(String),
    #[error("no tariff is set")]
    NoTariff,
    #[error("the household time zone is unknown")]
    TimeZoneUnknown,
    #[error("the plan cannot be approved: {0}")]
    NotApprovable(String),
    #[error("no energy plan is approved")]
    NoPlan,
}

impl From<LedgerError> for PlanError {
    fn from(error: LedgerError) -> Self {
        Self::Ledger(error.to_string())
    }
}

impl From<rusqlite::Error> for PlanError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Ledger(error.to_string())
    }
}

/// Tarifa, ako ju zadá vlastník.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tariff {
    /// Mena ako tri veľké písmená, napr. `EUR`.
    pub currency: String,
    pub periods: Vec<Period>,
}

/// Pásmo tarify: cena v dňoch a hodinách v miestnom čase.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Period {
    pub name: String,
    pub price_per_kwh: f64,
    /// Dni začiatku pásma, 1 = pondelok, 7 = nedeľa.
    pub days: Vec<u8>,
    /// Celá hodina `HH:00`. Keď je `to` skôr než `from`, pásmo prechádza cez
    /// polnoc do nasledujúceho dňa. Rovnaké `from` a `to` je celý deň.
    pub from: String,
    pub to: String,
}

/// Cena pre každú hodinu týždňa, pondelok 0:00 je prvá.
#[derive(Clone, Debug, PartialEq)]
pub struct PriceTable([Option<f64>; 168]);

impl PriceTable {
    /// Cena v hodine, do ktorej patrí okamih, alebo `None`, keď ju tarifa nemá.
    pub fn price_at(&self, zone: Tz, at: DateTime<Utc>) -> Option<f64> {
        let local = at.with_timezone(&zone);
        let slot = local.weekday().num_days_from_monday() as usize * 24 + local.hour() as usize;
        self.0[slot]
    }

    /// Koľko hodín týždňa má cenu.
    pub fn priced_hours(&self) -> usize {
        self.0.iter().filter(|price| price.is_some()).count()
    }
}

fn hour(raw: &str) -> Option<usize> {
    let (hours, minutes) = raw.split_once(':')?;
    if minutes != "00" || hours.len() != 2 {
        return None;
    }
    let hours: usize = hours.parse().ok()?;
    (hours < 24).then_some(hours)
}

/// Overí tarifu a zloží z nej cenu pre každú hodinu týždňa.
///
/// Prekrývajúce sa pásma sú chyba: tá istá hodina by mala dve ceny a plán by
/// náhodne vybral jednu. Hodina bez pásma ostane bez ceny a plán ju nepoužije.
pub fn validate(tariff: &Tariff) -> Result<PriceTable, PlanError> {
    let invalid = |reason: String| PlanError::InvalidTariff(reason);
    if tariff.currency.len() != 3 || !tariff.currency.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(invalid("currency must be three capital letters".to_owned()));
    }
    if tariff.periods.is_empty() || tariff.periods.len() > MAX_PERIODS {
        return Err(invalid(format!("1 to {MAX_PERIODS} periods")));
    }
    let mut table = [None; 168];
    for period in &tariff.periods {
        let name = period.name.trim();
        if name.is_empty() || name.chars().count() > 40 {
            return Err(invalid(
                "period name must have 1 to 40 characters".to_owned(),
            ));
        }
        if !period.price_per_kwh.is_finite()
            || period.price_per_kwh < 0.0
            || period.price_per_kwh > MAX_PRICE
        {
            return Err(invalid(format!(
                "{name}: price must be 0 to {MAX_PRICE} per kWh"
            )));
        }
        let mut days = period.days.clone();
        days.sort_unstable();
        days.dedup();
        if days.is_empty()
            || days.len() != period.days.len()
            || days.iter().any(|d| !(1..=7).contains(d))
        {
            return Err(invalid(format!("{name}: days are distinct numbers 1 to 7")));
        }
        let (Some(from), Some(to)) = (hour(&period.from), hour(&period.to)) else {
            return Err(invalid(format!(
                "{name}: from and to are whole hours HH:00"
            )));
        };
        let length = if to > from { to - from } else { 24 - from + to };
        for day in days {
            for offset in 0..length {
                let slot = ((day as usize - 1) * 24 + from + offset) % 168;
                if table[slot].is_some() {
                    return Err(invalid(format!(
                        "{name}: overlaps another period on day {} at {:02}:00",
                        slot / 24 + 1,
                        slot % 24
                    )));
                }
                table[slot] = Some(period.price_per_kwh);
            }
        }
    }
    Ok(PriceTable(table))
}

/// Tarifa, ako je uložená, a koľko týždňa pokrýva.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TariffView {
    pub tariff: Tariff,
    pub priced_hours: usize,
    /// Každá hodina týždňa má cenu.
    pub complete: bool,
    pub updated_at: String,
    pub updated_by: String,
}

fn view(tariff: Tariff, updated_at: String, updated_by: String) -> Result<TariffView, PlanError> {
    let priced_hours = validate(&tariff)?.priced_hours();
    Ok(TariffView {
        tariff,
        priced_hours,
        complete: priced_hours == 168,
        updated_at,
        updated_by,
    })
}

pub fn store(
    ledger: &Ledger,
    household_id: &str,
    tariff: Tariff,
    actor_id: &str,
    now: DateTime<Utc>,
) -> Result<TariffView, PlanError> {
    validate(&tariff)?;
    let at = now.to_rfc3339_opts(SecondsFormat::Secs, true);
    let json =
        serde_json::to_string(&tariff).map_err(|error| PlanError::Ledger(error.to_string()))?;
    ledger.connection().execute(
        "INSERT INTO energy_tariff (household_id, tariff_json, updated_at, updated_by)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(household_id) DO UPDATE SET tariff_json = excluded.tariff_json,
           updated_at = excluded.updated_at, updated_by = excluded.updated_by",
        params![household_id, json, at, actor_id],
    )?;
    view(tariff, at, actor_id.to_owned())
}

pub fn load(ledger: &Ledger, household_id: &str) -> Result<Option<TariffView>, PlanError> {
    let row: Option<(String, String, String)> = ledger
        .connection()
        .query_row(
            "SELECT tariff_json, updated_at, updated_by FROM energy_tariff WHERE household_id = ?1",
            [household_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((json, updated_at, updated_by)) = row else {
        return Ok(None);
    };
    let tariff: Tariff =
        serde_json::from_str(&json).map_err(|error| PlanError::Ledger(error.to_string()))?;
    view(tariff, updated_at, updated_by).map(Some)
}

/// Zariadenie, ktoré vlastník ponúka na posun do lacnejších hodín.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlexibleDevice {
    pub device_id: String,
    /// Koľko hodín denne musí zariadenie bežať (komfort), 1 až 23.
    pub run_hours_per_day: u8,
    /// Voliteľné okno v miestnom čase, v ktorom smie bežať (`HH:00`). Bez
    /// neho celý deň.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_to: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PreviewRequest {
    pub devices: Vec<FlexibleDevice>,
}

/// Hodina v pláne.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Slot {
    /// Začiatok hodiny v miestnom čase s posunom, napr. `2026-12-08T02:00:00+01:00`.
    pub start: String,
    pub price_per_kwh: f64,
}

/// Ako zariadenie naozaj bežalo za posledných 7 dní.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Baseline {
    pub kwh_per_day: f64,
    /// Priemerná cena energie, ktorú zariadenie odobralo, podľa tarify.
    pub average_price_per_kwh: Option<f64>,
    /// Podiel 7 dní, ktorý meranie pokrýva.
    pub coverage: f64,
    /// Podiel nameranej energie, pre ktorú tarifa mala cenu.
    pub priced_share: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DevicePlan {
    pub device_id: String,
    /// `planned` alebo `excluded`.
    pub status: &'static str,
    /// Pri `excluded`: `safety_critical`, `not_controllable`, `not_measured`
    /// alebo `not_enough_priced_hours`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    pub slots: Vec<Slot>,
    /// Výkon za behu vo W a odkiaľ je: `power_samples` (priemer bežiacich
    /// vzoriek) alebo `energy_counter` (denná spotreba delená hodinami behu).
    pub running_power_w: Option<f64>,
    pub power_basis: Option<&'static str>,
    pub planned_kwh_per_day: Option<f64>,
    pub planned_cost_per_day: Option<f64>,
    pub baseline: Option<Baseline>,
    /// Úspora za deň pri tej istej energii presunutej do vybraných hodín.
    pub savings_per_day: Option<f64>,
    /// `measured`: aspoň polovica týždňa zmeraná, 90 % energie s cenou a výkon
    /// z bežiacich vzoriek. Inak `low`; bez porovnania `none`.
    pub confidence: &'static str,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Preview {
    /// Vždy `true`: náhľad nič nevykonal.
    pub preview: bool,
    pub generated_at: String,
    pub time_zone: String,
    pub currency: String,
    pub horizon_from: String,
    pub horizon_to: String,
    pub devices: Vec<DevicePlan>,
}

pub(crate) fn round(value: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    (value * factor).round() / factor
}

pub(crate) fn window(device: &FlexibleDevice) -> Result<Option<(usize, usize)>, PlanError> {
    match (&device.allowed_from, &device.allowed_to) {
        (None, None) => Ok(None),
        (Some(from), Some(to)) => match (hour(from), hour(to)) {
            (Some(from), Some(to)) if from != to => Ok(Some((from, to))),
            _ => Err(PlanError::InvalidRequest(format!(
                "{}: allowed window is two different whole hours HH:00",
                device.device_id
            ))),
        },
        _ => Err(PlanError::InvalidRequest(format!(
            "{}: allowed_from and allowed_to go together",
            device.device_id
        ))),
    }
}

/// Hodiny plánovacieho dňa `date` ako začiatky v UTC: okno zariadenia, ktoré
/// v ten deň začína, bez okna celý miestny deň.
///
/// Okno cez polnoc patrí dňu, v ktorom začína: `20:00`–`07:00` v pondelok
/// pokrýva aj utorňajšie ráno. Hodina, ktorú prechod na letný čas preskočí,
/// neexistuje; hodina, ktorú zimný čas zopakuje, je v dni dvakrát.
fn day_hours(zone: Tz, date: NaiveDate, window: Option<(usize, usize)>) -> Vec<DateTime<Utc>> {
    let mut local: Vec<(NaiveDate, usize)> = Vec::new();
    match window {
        None => local.extend((0..24).map(|hour| (date, hour))),
        Some((from, to)) if from < to => local.extend((from..to).map(|hour| (date, hour))),
        Some((from, to)) => {
            local.extend((from..24).map(|hour| (date, hour)));
            if let Some(next) = date.succ_opt() {
                local.extend((0..to).map(|hour| (next, hour)));
            }
        }
    }
    local
        .into_iter()
        .filter_map(|(day, hour)| day.and_hms_opt(hour as u32, 0, 0))
        .flat_map(|naive| match zone.from_local_datetime(&naive) {
            LocalResult::Single(at) => vec![at],
            LocalResult::Ambiguous(first, second) => vec![first, second],
            LocalResult::None => Vec::new(),
        })
        .map(|at| at.with_timezone(&Utc))
        .collect()
}

/// Najlacnejšie hodiny plánovacieho dňa `date`, zoradené podľa času, s cenou.
/// Pri rovnakej cene skoršia. `None`, keď má deň menej hodín s cenou, než
/// zariadenie potrebuje.
///
/// Náhľad aj vykonanie vyberajú hodiny touto funkciou, takže náhľad ukazuje
/// presne to, čo by sa vykonalo.
pub(crate) fn day_slots(
    table: &PriceTable,
    zone: Tz,
    date: NaiveDate,
    window: Option<(usize, usize)>,
    hours: usize,
) -> Option<Vec<(DateTime<Utc>, f64)>> {
    let mut candidates: Vec<(DateTime<Utc>, f64)> = day_hours(zone, date, window)
        .into_iter()
        .filter_map(|at| table.price_at(zone, at).map(|price| (at, price)))
        .collect();
    if candidates.len() < hours {
        return None;
    }
    candidates.sort_by(|left, right| left.1.total_cmp(&right.1).then(left.0.cmp(&right.0)));
    candidates.truncate(hours);
    candidates.sort_by_key(|(at, _)| *at);
    Some(candidates)
}

/// Súvislé behy z hodín: `(zapnúť, vypnúť)`. Hodiny, ktoré na seba nadväzujú,
/// aj cez hranicu plánovacích dní, sú jeden beh.
pub(crate) fn runs(mut starts: Vec<DateTime<Utc>>) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    starts.sort();
    starts.dedup();
    let mut runs: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
    for start in starts {
        let end = start + Duration::hours(1);
        match runs.last_mut() {
            Some(last) if last.1 == start => last.1 = end,
            _ => runs.push((start, end)),
        }
    }
    runs
}

/// Náhľad plánu na najbližších 24 hodín. Nič nevykoná.
#[allow(clippy::too_many_arguments)]
pub fn preview(
    ledger: &Ledger,
    household_id: &str,
    request: &PreviewRequest,
    devices: &[Device],
    readings: &[EnergyReading],
    registry: &RegistrySnapshot,
    sensitive: &[String],
    now: DateTime<Utc>,
) -> Result<Preview, PlanError> {
    if request.devices.is_empty() || request.devices.len() > MAX_DEVICES {
        return Err(PlanError::InvalidRequest(format!(
            "1 to {MAX_DEVICES} devices"
        )));
    }
    let mut seen = std::collections::BTreeSet::new();
    for device in &request.devices {
        if !seen.insert(device.device_id.as_str()) {
            return Err(PlanError::InvalidRequest(format!(
                "{} is listed twice",
                device.device_id
            )));
        }
        if !(1..=23).contains(&device.run_hours_per_day) {
            return Err(PlanError::InvalidRequest(format!(
                "{}: run_hours_per_day is 1 to 23",
                device.device_id
            )));
        }
        window(device)?;
    }
    let tariff = load(ledger, household_id)?.ok_or(PlanError::NoTariff)?;
    let table = validate(&tariff.tariff)?;
    let zone: Tz = registry
        .time_zone
        .as_deref()
        .and_then(|name| name.parse().ok())
        .ok_or(PlanError::TimeZoneUnknown)?;

    let horizon_end = now + Duration::hours(HORIZON_HOURS);
    let today = now.with_timezone(&zone).date_naive();
    let overview = energy::overview(ledger, devices, readings, registry, sensitive, now)?;

    let mut plans = Vec::new();
    for wanted in &request.devices {
        let excluded = |reason: &'static str| DevicePlan {
            device_id: wanted.device_id.clone(),
            status: "excluded",
            reason: Some(reason),
            slots: Vec::new(),
            running_power_w: None,
            power_basis: None,
            planned_kwh_per_day: None,
            planned_cost_per_day: None,
            baseline: None,
            savings_per_day: None,
            confidence: "none",
        };
        // Citlivé zariadenie sa neobmedzí nikdy, aj keď ho vlastník vybral.
        if sensitive.contains(&wanted.device_id) {
            plans.push(excluded("safety_critical"));
            continue;
        }
        let Some(measured) = overview
            .devices
            .iter()
            .find(|device| device.device_id == wanted.device_id)
            .filter(|_| {
                devices
                    .iter()
                    .any(|device| device.device_id == wanted.device_id && device.writable)
            })
        else {
            plans.push(excluded("not_controllable"));
            continue;
        };
        let hours = wanted.run_hours_per_day as usize;
        let power = measured
            .sensors
            .iter()
            .find(|sensor| sensor.sensor.kind == EnergyKind::Power);
        let counter = measured
            .sensors
            .iter()
            .find(|sensor| sensor.sensor.kind == EnergyKind::Energy && sensor.sensor.cumulative);
        let week_ago = now - Duration::days(7);

        let running = match power {
            Some(sensor) => {
                let samples = energy::samples(ledger, &sensor.sensor.sensor_id, week_ago, now)?;
                let on: Vec<f64> = samples
                    .iter()
                    .map(|(value, _)| *value)
                    .filter(|value| *value >= RUNNING_THRESHOLD_W)
                    .collect();
                (!on.is_empty()).then(|| {
                    (
                        on.iter().sum::<f64>() / on.len() as f64,
                        "power_samples",
                        on.len() >= MIN_RUNNING_SAMPLES,
                    )
                })
            }
            None => None,
        };
        let running = running.or_else(|| {
            let sensor = counter?;
            let consumption = &sensor.last_7d;
            let kwh = consumption.kwh?;
            let days = 7.0 * consumption.coverage;
            (days > 0.0 && kwh > 0.0)
                .then(|| (kwh / days / hours as f64 * 1000.0, "energy_counter", false))
        });
        let Some((running_w, basis, power_measured)) = running else {
            plans.push(excluded("not_measured"));
            continue;
        };

        let allowed = window(wanted)?;
        // Každý z najbližších siedmich plánovacích dní musí mať kedy bežať.
        let Some(week) = (0..PLAN_DAYS_CHECKED)
            .map(|offset| day_slots(&table, zone, today + Duration::days(offset), allowed, hours))
            .collect::<Option<Vec<_>>>()
        else {
            plans.push(excluded("not_enough_priced_hours"));
            continue;
        };
        // Hodiny, ktoré by sa po schválení teraz vykonali v najbližších 24
        // hodinách. Včerajší plánovací deň môže cez polnoc siahať do dneška.
        let yesterday = day_slots(&table, zone, today - Duration::days(1), allowed, hours);
        let slots: Vec<(DateTime<Utc>, f64)> = yesterday
            .iter()
            .flatten()
            .chain(week[0].iter())
            .chain(week[1].iter())
            .filter(|(at, _)| *at >= now && *at < horizon_end)
            .copied()
            .collect();

        // Cena za deň je priemer týždňa: tarifa sa môže líšiť podľa dňa.
        let week_prices: Vec<f64> = week.iter().flatten().map(|(_, price)| *price).collect();
        let planned_price = week_prices.iter().sum::<f64>() / week_prices.len() as f64;
        let planned_kwh = running_w / 1000.0 * hours as f64;
        let planned_cost = planned_kwh * planned_price;

        let baseline_sensor = counter.or(power);
        let baseline = match baseline_sensor {
            Some(sensor) => measure(
                ledger,
                sensor.sensor.kind,
                &sensor.sensor.sensor_id,
                &table,
                zone,
                now - Duration::days(7),
                now,
            )?,
            None => None,
        };
        let savings = baseline
            .as_ref()
            .and_then(|baseline| baseline.average_price_per_kwh)
            .map(|price| round((price - planned_price) * planned_kwh, 4));
        let confidence = match &baseline {
            None => "none",
            Some(baseline)
                if baseline.coverage >= 0.5 && baseline.priced_share >= 0.9 && power_measured =>
            {
                "measured"
            }
            Some(_) => "low",
        };
        plans.push(DevicePlan {
            device_id: wanted.device_id.clone(),
            status: "planned",
            reason: None,
            slots: slots
                .iter()
                .map(|(at, price)| Slot {
                    start: at
                        .with_timezone(&zone)
                        .to_rfc3339_opts(SecondsFormat::Secs, false),
                    price_per_kwh: *price,
                })
                .collect(),
            running_power_w: Some(round(running_w, 1)),
            power_basis: Some(basis),
            planned_kwh_per_day: Some(round(planned_kwh, 4)),
            planned_cost_per_day: Some(round(planned_cost, 4)),
            baseline,
            savings_per_day: savings,
            confidence,
        });
    }
    Ok(Preview {
        preview: true,
        generated_at: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        time_zone: zone.name().to_owned(),
        currency: tariff.tariff.currency,
        horizon_from: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        horizon_to: horizon_end.to_rfc3339_opts(SecondsFormat::Secs, true),
        devices: plans,
    })
}

/// Ako zariadenie bežalo v období `[from, to]` a za akú priemernú cenu podľa
/// tarify. `coverage` je podiel obdobia, ktorý meranie pokrýva.
///
/// Cena úseku medzi dvomi vzorkami je cena hodiny jeho stredu. Úsek dlhší ako
/// 15 minút sa neoceňuje, lebo nevieme, v ktorej hodine energia ubehla; jeho
/// energia sa zaráta do spotreby, ale zníži `priced_share`.
pub(crate) fn measure(
    ledger: &Ledger,
    kind: EnergyKind,
    sensor_id: &str,
    table: &PriceTable,
    zone: Tz,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Option<Baseline>, PlanError> {
    let window = to - from;
    if window <= Duration::zero() {
        return Ok(None);
    }
    let samples = energy::samples(ledger, sensor_id, from, to)?;
    let mut covered = 0i64;
    let mut kwh_total = 0.0;
    let mut kwh_priced = 0.0;
    let mut cost = 0.0;
    for pair in samples.windows(2) {
        let ((before, start), (after, end)) = (pair[0], pair[1]);
        let seconds = (end - start).num_seconds();
        let kwh = match kind {
            EnergyKind::Energy => {
                covered += seconds;
                if after >= before {
                    after - before
                } else {
                    after
                }
            }
            EnergyKind::Power => {
                if seconds > MAX_GAP_SECONDS {
                    continue;
                }
                covered += seconds;
                (before + after) / 2.0 * seconds as f64 / 3_600_000.0
            }
        };
        kwh_total += kwh;
        if seconds <= MAX_GAP_SECONDS {
            if let Some(price) = table.price_at(zone, start + Duration::seconds(seconds / 2)) {
                kwh_priced += kwh;
                cost += kwh * price;
            }
        }
    }
    if covered == 0 {
        return Ok(None);
    }
    let days = covered as f64 / 86_400.0;
    Ok(Some(Baseline {
        kwh_per_day: round(kwh_total / days, 4),
        average_price_per_kwh: (kwh_priced > 0.0).then(|| round(cost / kwh_priced, 4)),
        coverage: round((covered as f64 / window.num_seconds() as f64).min(1.0), 3),
        priced_share: if kwh_total > 0.0 {
            round(kwh_priced / kwh_total, 3)
        } else {
            0.0
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ha::{Availability, StateSource};

    const HOME: &str = "pilot-home";

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn period(name: &str, price: f64, from: &str, to: &str) -> Period {
        Period {
            name: name.to_owned(),
            price_per_kwh: price,
            days: (1..=7).collect(),
            from: from.to_owned(),
            to: to.to_owned(),
        }
    }

    /// Dvojtarifa: nízka 22:00–06:00, vysoká 06:00–22:00.
    fn two_rate() -> Tariff {
        Tariff {
            currency: "EUR".to_owned(),
            periods: vec![
                period("nízka", 0.10, "22:00", "06:00"),
                period("vysoká", 0.20, "06:00", "22:00"),
            ],
        }
    }

    #[test]
    fn a_tariff_across_midnight_covers_the_week_and_overlaps_are_refused() {
        let table = validate(&two_rate()).unwrap();
        assert_eq!(table.priced_hours(), 168);
        let utc: Tz = "UTC".parse().unwrap();
        // Pondelok 23:00 aj utorok 05:00 patria nízkej tarife z pondelka.
        assert_eq!(table.price_at(utc, at("2026-12-07T23:00:00Z")), Some(0.10));
        assert_eq!(table.price_at(utc, at("2026-12-08T05:59:00Z")), Some(0.10));
        assert_eq!(table.price_at(utc, at("2026-12-08T06:00:00Z")), Some(0.20));

        let mut overlapping = two_rate();
        overlapping.periods[1].from = "05:00".to_owned();
        assert!(matches!(
            validate(&overlapping),
            Err(PlanError::InvalidTariff(_))
        ));

        for broken in [
            Tariff {
                currency: "eur".to_owned(),
                ..two_rate()
            },
            Tariff {
                periods: vec![period("x", 0.1, "22:30", "06:00")],
                ..two_rate()
            },
            Tariff {
                periods: vec![period("x", -1.0, "22:00", "06:00")],
                ..two_rate()
            },
            Tariff {
                periods: vec![Period {
                    days: vec![1, 1],
                    ..period("x", 0.1, "22:00", "06:00")
                }],
                ..two_rate()
            },
            Tariff {
                periods: vec![Period {
                    days: vec![8],
                    ..period("x", 0.1, "22:00", "06:00")
                }],
                ..two_rate()
            },
        ] {
            assert!(
                matches!(validate(&broken), Err(PlanError::InvalidTariff(_))),
                "{broken:?}"
            );
        }

        // Neúplná tarifa je platná; hodiny bez ceny plán nepoužije.
        let night_only = Tariff {
            periods: vec![period("nízka", 0.1, "22:00", "06:00")],
            ..two_rate()
        };
        assert_eq!(validate(&night_only).unwrap().priced_hours(), 56);
    }

    #[test]
    fn tariff_hours_follow_summer_and_winter_time() {
        let table = validate(&two_rate()).unwrap();
        let bratislava: Tz = "Europe/Bratislava".parse().unwrap();
        // V zime je 21:30 UTC 22:30 miestneho času, v lete 23:30. Obe nízka.
        assert_eq!(
            table.price_at(bratislava, at("2026-12-07T21:30:00Z")),
            Some(0.10)
        );
        // 04:30 UTC je v lete 06:30 (vysoká), v zime 05:30 (nízka).
        assert_eq!(
            table.price_at(bratislava, at("2026-07-07T04:30:00Z")),
            Some(0.20)
        );
        assert_eq!(
            table.price_at(bratislava, at("2026-12-07T04:30:00Z")),
            Some(0.10)
        );
    }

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

    fn power_reading(sensor: &str, value: f64) -> EnergyReading {
        EnergyReading {
            sensor_id: sensor.to_owned(),
            name: sensor.to_owned(),
            kind: EnergyKind::Power,
            value: Some(value),
            cumulative: false,
            observed_at: None,
            availability: Availability::Online,
        }
    }

    struct Home {
        ledger: Ledger,
        devices: Vec<Device>,
        readings: Vec<EnergyReading>,
        registry: RegistrySnapshot,
    }

    const NOW: &str = "2026-12-07T12:30:00Z";

    /// Bojler, ktorý posledné štyri dni bežal 2 kW od 10:00 do 13:00 UTC,
    /// teda vo vysokej tarife; citlivý kotol a zásuvka bez merania.
    fn home() -> Home {
        let ledger = Ledger::open(":memory:").unwrap();
        store(&ledger, HOME, two_rate(), "owner", at(NOW)).unwrap();
        let mut registry = RegistrySnapshot {
            time_zone: Some("UTC".to_owned()),
            ..Default::default()
        };
        for (device, hardware) in [
            ("ha:switch.boiler", "ha:hw-boiler"),
            ("ha:switch.heater", "ha:hw-heater"),
        ] {
            registry
                .hardware_ref_of_device
                .insert(device.to_owned(), hardware.to_owned());
        }
        for (sensor, hardware) in [
            ("ha:sensor.boiler_power", "ha:hw-boiler"),
            ("ha:sensor.heater_power", "ha:hw-heater"),
        ] {
            registry
                .hardware_ref_of_sensor
                .insert(sensor.to_owned(), hardware.to_owned());
        }
        let mut t = at(NOW) - Duration::days(4);
        while t <= at(NOW) {
            let running = (10..13).contains(&t.hour());
            energy::record(
                &ledger,
                &[power_reading(
                    "ha:sensor.boiler_power",
                    if running { 2000.0 } else { 0.0 },
                )],
                t,
            )
            .unwrap();
            t += Duration::minutes(5);
        }
        Home {
            ledger,
            devices: vec![
                device("ha:switch.boiler"),
                device("ha:switch.heater"),
                device("ha:switch.lamp"),
            ],
            readings: vec![
                power_reading("ha:sensor.boiler_power", 0.0),
                power_reading("ha:sensor.heater_power", 1500.0),
            ],
            registry,
        }
    }

    fn flexible(id: &str, hours: u8) -> FlexibleDevice {
        FlexibleDevice {
            device_id: id.to_owned(),
            run_hours_per_day: hours,
            allowed_from: None,
            allowed_to: None,
        }
    }

    fn run(home: &Home, devices: Vec<FlexibleDevice>) -> Result<Preview, PlanError> {
        preview(
            &home.ledger,
            HOME,
            &PreviewRequest { devices },
            &home.devices,
            &home.readings,
            &home.registry,
            &["ha:switch.heater".to_owned()],
            at(NOW),
        )
    }

    #[test]
    fn the_plan_moves_the_same_energy_to_the_cheapest_hours_and_says_how_sure_it_is() {
        let home = home();
        let plan = run(&home, vec![flexible("ha:switch.boiler", 3)]).unwrap();
        assert!(plan.preview);
        assert_eq!(plan.horizon_from, "2026-12-07T12:30:00Z");
        let boiler = &plan.devices[0];
        assert_eq!(boiler.status, "planned");
        let starts: Vec<_> = boiler
            .slots
            .iter()
            .map(|slot| slot.start.as_str())
            .collect();
        // Bez okna je plánovací deň miestny deň. Dnešné najlacnejšie hodiny
        // (00:00–03:00) už prešli, takže v najbližších 24 hodinách sú zajtrajšie.
        assert_eq!(
            starts,
            [
                "2026-12-08T00:00:00+00:00",
                "2026-12-08T01:00:00+00:00",
                "2026-12-08T02:00:00+00:00"
            ]
        );
        assert_eq!(boiler.running_power_w, Some(2000.0));
        assert_eq!(boiler.power_basis, Some("power_samples"));
        assert_eq!(boiler.planned_kwh_per_day, Some(6.0));
        assert_eq!(boiler.planned_cost_per_day, Some(0.6));
        let baseline = boiler.baseline.as_ref().unwrap();
        assert_eq!(baseline.average_price_per_kwh, Some(0.2));
        assert_eq!(baseline.priced_share, 1.0);
        assert!(
            baseline.coverage > 0.5 && baseline.coverage < 0.6,
            "{}",
            baseline.coverage
        );
        // Tá istá energia, o 0,10 €/kWh lacnejšie: 6 kWh × 0,10.
        assert_eq!(boiler.savings_per_day, Some(0.6));
        assert_eq!(boiler.confidence, "measured");
    }

    #[test]
    fn sensitive_unknown_and_unmetered_devices_are_never_planned() {
        let home = home();
        let plan = run(
            &home,
            vec![
                flexible("ha:switch.heater", 2),
                flexible("ha:switch.missing", 2),
                flexible("ha:switch.lamp", 2),
            ],
        )
        .unwrap();
        let reasons: Vec<_> = plan
            .devices
            .iter()
            .map(|device| (device.status, device.reason, device.slots.len()))
            .collect();
        assert_eq!(
            reasons,
            [
                ("excluded", Some("safety_critical"), 0),
                ("excluded", Some("not_controllable"), 0),
                ("excluded", Some("not_measured"), 0),
            ]
        );
    }

    #[test]
    fn the_allowed_window_limits_the_hours() {
        let home = home();
        let mut daytime = flexible("ha:switch.boiler", 2);
        daytime.allowed_from = Some("14:00".to_owned());
        daytime.allowed_to = Some("18:00".to_owned());
        let plan = run(&home, vec![daytime]).unwrap();
        let starts: Vec<_> = plan.devices[0]
            .slots
            .iter()
            .map(|slot| slot.start.as_str())
            .collect();
        assert_eq!(
            starts,
            ["2026-12-07T14:00:00+00:00", "2026-12-07T15:00:00+00:00"]
        );
        // Vo vysokej tarife sa neušetrí nič, a plán to tak aj povie.
        assert_eq!(plan.devices[0].savings_per_day, Some(0.0));

        let mut too_narrow = flexible("ha:switch.boiler", 5);
        too_narrow.allowed_from = Some("14:00".to_owned());
        too_narrow.allowed_to = Some("16:00".to_owned());
        let plan = run(&home, vec![too_narrow]).unwrap();
        assert_eq!(plan.devices[0].reason, Some("not_enough_priced_hours"));
    }

    #[test]
    fn a_plan_needs_a_tariff_a_time_zone_and_a_sane_request() {
        let mut home = home();
        for broken in [
            vec![],
            vec![flexible("ha:switch.boiler", 0)],
            vec![
                flexible("ha:switch.boiler", 2),
                flexible("ha:switch.boiler", 3),
            ],
            vec![FlexibleDevice {
                allowed_from: Some("14:00".to_owned()),
                ..flexible("ha:switch.boiler", 2)
            }],
        ] {
            assert!(matches!(
                run(&home, broken),
                Err(PlanError::InvalidRequest(_))
            ));
        }

        home.registry.time_zone = None;
        assert_eq!(
            run(&home, vec![flexible("ha:switch.boiler", 2)]),
            Err(PlanError::TimeZoneUnknown)
        );

        let empty = Home {
            ledger: Ledger::open(":memory:").unwrap(),
            ..home
        };
        assert_eq!(
            run(&empty, vec![flexible("ha:switch.boiler", 2)]),
            Err(PlanError::NoTariff)
        );
    }

    #[test]
    fn a_plan_day_follows_its_window_across_midnight_and_clock_changes() {
        let table = validate(&two_rate()).unwrap();
        let bratislava: Tz = "Europe/Bratislava".parse().unwrap();
        let night = Some((22, 6));
        let date = |raw: &str| NaiveDate::parse_from_str(raw, "%Y-%m-%d").unwrap();

        // Obyčajná noc: okno 22:00–06:00 má 8 hodín a patrí dňu začiatku.
        let slots = day_slots(&table, bratislava, date("2026-12-07"), night, 8).unwrap();
        assert_eq!(slots.first().unwrap().0, at("2026-12-07T21:00:00Z"));
        assert_eq!(slots.last().unwrap().0, at("2026-12-08T04:00:00Z"));
        assert!(day_slots(&table, bratislava, date("2026-12-07"), night, 9).is_none());

        // Zimný čas zopakuje 02:00, noc má 9 hodín; letný ju preskočí, má 7.
        assert_eq!(
            day_slots(&table, bratislava, date("2026-10-24"), night, 9).map(|s| s.len()),
            Some(9)
        );
        assert!(day_slots(&table, bratislava, date("2026-03-28"), night, 8).is_none());
        assert_eq!(
            day_slots(&table, bratislava, date("2026-03-28"), night, 7).map(|s| s.len()),
            Some(7)
        );

        // Nadväzujúce hodiny sú jeden beh, aj cez hranicu plánovacích dní.
        let hours = |raw: &[&str]| raw.iter().map(|raw| at(raw)).collect::<Vec<_>>();
        assert_eq!(
            runs(hours(&[
                "2026-12-08T00:00:00Z",
                "2026-12-07T23:00:00Z",
                "2026-12-08T03:00:00Z",
                "2026-12-08T00:00:00Z",
            ])),
            [
                (at("2026-12-07T23:00:00Z"), at("2026-12-08T01:00:00Z")),
                (at("2026-12-08T03:00:00Z"), at("2026-12-08T04:00:00Z")),
            ]
        );
    }

    #[test]
    fn a_device_without_prices_on_some_day_is_not_planned() {
        let home = home();
        // Tarifa iba na pracovné dni: v sobotu a nedeľu by bojler nemal kedy bežať.
        let weekdays = Tariff {
            periods: vec![Period {
                days: (1..=5).collect(),
                ..period("nízka", 0.10, "22:00", "06:00")
            }],
            ..two_rate()
        };
        store(&home.ledger, HOME, weekdays, "owner", at(NOW)).unwrap();
        let plan = run(&home, vec![flexible("ha:switch.boiler", 2)]).unwrap();
        assert_eq!(plan.devices[0].reason, Some("not_enough_priced_hours"));
    }

    #[test]
    fn the_stored_tariff_reads_back_with_its_coverage() {
        let ledger = Ledger::open(":memory:").unwrap();
        assert_eq!(load(&ledger, HOME).unwrap(), None);
        let night_only = Tariff {
            periods: vec![period("nízka", 0.1, "22:00", "06:00")],
            ..two_rate()
        };
        store(&ledger, HOME, night_only.clone(), "owner", at(NOW)).unwrap();
        let view = load(&ledger, HOME).unwrap().unwrap();
        assert_eq!(view.tariff, night_only);
        assert_eq!(view.priced_hours, 56);
        assert!(!view.complete);
        assert_eq!(view.updated_by, "owner");
        assert!(store(
            &ledger,
            HOME,
            Tariff {
                currency: "x".to_owned(),
                ..two_rate()
            },
            "owner",
            at(NOW)
        )
        .is_err());
        assert_eq!(
            load(&ledger, HOME).unwrap().unwrap().tariff,
            night_only,
            "a refused tariff keeps the old one"
        );
    }
}
