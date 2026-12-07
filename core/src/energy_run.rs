//! ELYSIUM-497, krok 3: schválený energetický plán, jeho denné vykonanie a
//! vyhodnotenie na skutočnej spotrebe.
//!
//! * Vlastník schváli plán, ktorý videl v náhľade (`PUT /v1/energy/plan`).
//!   Plán s vylúčeným zariadením sa neschváli celý: vlastník by schválil iné
//!   zariadenia, než si myslí.
//! * Každý plánovací deň sa z tarify vyberú najlacnejšie hodiny v okne
//!   zariadenia, rovnakou funkciou ako v náhľade. Genesis zariadenie zapne na
//!   začiatku behu a vypne na jeho konci cez tú istú cestu povelov ako panel
//!   (ledger, idempotencia, dôkazy). **Medzi prechodmi nerobí nič**, takže
//!   ručnú zmenu nepretláča.
//! * Prechod sa nevykoná neskoro. Keď Genesis v jeho čase nebežala, zapíše sa
//!   ako `missed`. Vlastník schválil „o 22:00“, nie „kedykoľvek neskôr“.
//! * Citlivé zariadenie sa overuje pred každým povelom, nie iba pri schválení.
//! * Vyhodnotenie porovná týždeň pred schválením s dňami po ňom na tej istej
//!   tarife a pri každom čísle povie, čo ho oslabuje.

use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::{
    energy::{self, Overview},
    energy_plan::{
        self, day_slots, measure, round, runs, window, Baseline, FlexibleDevice, PlanError,
        Preview, PriceTable,
    },
    ha::EnergyKind,
    ledger::{Ledger, Status},
};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS energy_plans (
       plan_id TEXT PRIMARY KEY,
       household_id TEXT NOT NULL,
       devices_json TEXT NOT NULL,
       preview_json TEXT NOT NULL,
       approved_at TEXT NOT NULL,
       approved_by TEXT NOT NULL,
       stopped_at TEXT,
       stopped_by TEXT,
       stop_reason TEXT
     );
     CREATE UNIQUE INDEX IF NOT EXISTS energy_plans_one_active
       ON energy_plans(household_id) WHERE stopped_at IS NULL;
     CREATE TABLE IF NOT EXISTS energy_plan_actions (
       plan_id TEXT NOT NULL REFERENCES energy_plans(plan_id),
       device_id TEXT NOT NULL,
       due_at TEXT NOT NULL,
       power INTEGER NOT NULL,
       outcome TEXT NOT NULL,
       reason TEXT,
       command_id TEXT,
       recorded_at TEXT NOT NULL,
       PRIMARY KEY (plan_id, device_id, due_at, power)
     );
     CREATE INDEX IF NOT EXISTS energy_plan_actions_due
       ON energy_plan_actions(due_at);";

/// Prechod sa vykoná najneskôr 10 minút po svojom čase, inak je `missed`.
pub const GRACE_MINUTES: i64 = 10;
/// Vyhodnotenie berie najviac 28 dní po schválení. Týždeň pred schválením sa
/// tak ešte zmestí do 35-dňovej retencie vzoriek.
pub const EVALUATION_DAYS: i64 = 28;
/// Od koľkých zmeraných dní po schválení sa výsledku dá veriť.
const MIN_EVALUATION_DAYS: usize = 3;
/// Deň po schválení sa započíta, keď ho meranie pokrýva aspoň z polovice.
const MIN_DAY_COVERAGE: f64 = 0.5;
const ACTIONS_SHOWN: usize = 100;

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn parse(raw: &str) -> Result<DateTime<Utc>, PlanError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|error| PlanError::Ledger(error.to_string()))
}

fn local(at: DateTime<Utc>, zone: Tz) -> String {
    at.with_timezone(&zone)
        .to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// Schválený plán, ktorý práve platí.
#[derive(Clone, Debug, PartialEq)]
pub struct Active {
    pub plan_id: String,
    pub approved_at: DateTime<Utc>,
    pub approved_by: String,
    pub devices: Vec<FlexibleDevice>,
    /// Náhľad, ktorý vlastník schválil, s očakávanou úsporou.
    pub preview: Value,
}

/// Schváli plán z náhľadu, ktorý práve vznikol z tej istej požiadavky.
///
/// Predchádzajúci plán sa ukončí ako `replaced`. Vráti nový `plan_id`.
pub fn approve(
    ledger: &Ledger,
    household_id: &str,
    devices: &[FlexibleDevice],
    preview: &Preview,
    approved_by: &str,
    now: DateTime<Utc>,
) -> Result<String, PlanError> {
    let refused: Vec<String> = preview
        .devices
        .iter()
        .filter(|device| device.status != "planned")
        .map(|device| {
            format!(
                "{}: {}",
                device.device_id,
                device.reason.unwrap_or(device.status)
            )
        })
        .collect();
    if !refused.is_empty() {
        return Err(PlanError::NotApprovable(refused.join(", ")));
    }
    let plan_id = format!("energy-plan:{}", Uuid::new_v4());
    let devices_json =
        serde_json::to_string(devices).map_err(|error| PlanError::Ledger(error.to_string()))?;
    let preview_json =
        serde_json::to_string(preview).map_err(|error| PlanError::Ledger(error.to_string()))?;
    let transaction = ledger.connection().unchecked_transaction()?;
    transaction.execute(
        "UPDATE energy_plans SET stopped_at = ?2, stopped_by = ?3, stop_reason = 'replaced'
         WHERE household_id = ?1 AND stopped_at IS NULL",
        params![household_id, stamp(now), approved_by],
    )?;
    transaction.execute(
        "INSERT INTO energy_plans
           (plan_id, household_id, devices_json, preview_json, approved_at, approved_by)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            plan_id,
            household_id,
            devices_json,
            preview_json,
            stamp(now),
            approved_by
        ],
    )?;
    transaction.commit()?;
    Ok(plan_id)
}

/// Ukončí platný plán. Zariadenia ostanú, ako sú: plán, ktorý vlastník
/// zastavil, už nesmie nič prepnúť, ani späť.
pub fn stop(
    ledger: &Ledger,
    household_id: &str,
    stopped_by: &str,
    now: DateTime<Utc>,
) -> Result<String, PlanError> {
    let plan = active(ledger, household_id)?.ok_or(PlanError::NoPlan)?;
    ledger.connection().execute(
        "UPDATE energy_plans SET stopped_at = ?2, stopped_by = ?3, stop_reason = 'stopped'
         WHERE plan_id = ?1 AND stopped_at IS NULL",
        params![plan.plan_id, stamp(now), stopped_by],
    )?;
    Ok(plan.plan_id)
}

pub fn active(ledger: &Ledger, household_id: &str) -> Result<Option<Active>, PlanError> {
    let row = ledger
        .connection()
        .query_row(
            "SELECT plan_id, approved_at, approved_by, devices_json, preview_json
             FROM energy_plans WHERE household_id = ?1 AND stopped_at IS NULL",
            [household_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((plan_id, approved_at, approved_by, devices, preview)) = row else {
        return Ok(None);
    };
    Ok(Some(Active {
        plan_id,
        approved_at: parse(&approved_at)?,
        approved_by,
        devices: serde_json::from_str(&devices)
            .map_err(|error| PlanError::Ledger(error.to_string()))?,
        preview: serde_json::from_str(&preview)
            .map_err(|error| PlanError::Ledger(error.to_string()))?,
    }))
}

/// Behy zariadenia v plánovacích dňoch okolo `today`: `(zapnúť, vypnúť)`.
///
/// Stačia tri dni. Okno je kratšie ako deň, takže včerajší plánovací deň siaha
/// najviac do dneška, a beh, ktorý končí o polnoci, nadväzuje iba na zajtrajší.
fn device_runs(
    table: &PriceTable,
    zone: Tz,
    device: &FlexibleDevice,
    today: NaiveDate,
) -> Result<Vec<(DateTime<Utc>, DateTime<Utc>)>, PlanError> {
    let allowed = window(device)?;
    let hours = device.run_hours_per_day as usize;
    let starts = (-1..=1)
        .filter_map(|offset| day_slots(table, zone, today + Duration::days(offset), allowed, hours))
        .flatten()
        .map(|(at, _)| at)
        .collect();
    Ok(runs(starts))
}

/// Prechod plánu: zapnúť alebo vypnúť zariadenie v danom čase.
#[derive(Clone, Debug, PartialEq)]
pub struct Transition {
    pub plan_id: String,
    pub approved_by: String,
    pub device_id: String,
    pub due_at: DateTime<Utc>,
    pub power: bool,
}

impl Transition {
    /// Ten istý prechod má vždy ten istý kľúč, takže sa po reštarte
    /// neodošle druhýkrát.
    pub fn idempotency_key(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.plan_id,
            self.device_id,
            stamp(self.due_at),
            if self.power { "on" } else { "off" }
        )
    }
}

/// Časové pásmo domácnosti a tarifa, z ktorých sa počíta rozvrh.
pub struct Pricing {
    pub zone: Tz,
    pub table: PriceTable,
    /// Od kedy platí súčasná tarifa.
    pub tariff_since: DateTime<Utc>,
}

pub fn pricing(
    ledger: &Ledger,
    household_id: &str,
    time_zone: Option<&str>,
) -> Result<Option<Pricing>, PlanError> {
    let Some(zone) = time_zone.and_then(|name| name.parse::<Tz>().ok()) else {
        return Ok(None);
    };
    let Some(tariff) = energy_plan::load(ledger, household_id)? else {
        return Ok(None);
    };
    Ok(Some(Pricing {
        zone,
        table: energy_plan::validate(&tariff.tariff)?,
        tariff_since: parse(&tariff.updated_at)?,
    }))
}

/// Prechody platného plánu, ktoré sú na rade a ešte nemajú záznam. Tie,
/// ktorým uplynulo `GRACE_MINUTES`, zapíše ako `missed` a nevráti.
///
/// Prechody pred schválením a pred poslednou zmenou tarify sa neberú: rozvrh
/// sa počíta zo súčasnej tarify a jej staré hodiny by sa javili ako vynechané.
pub fn due(
    ledger: &Ledger,
    household_id: &str,
    pricing: &Pricing,
    now: DateTime<Utc>,
) -> Result<Vec<Transition>, PlanError> {
    let Some(plan) = active(ledger, household_id)? else {
        return Ok(Vec::new());
    };
    let effective = plan.approved_at.max(pricing.tariff_since);
    let today = now.with_timezone(&pricing.zone).date_naive();
    let mut due = Vec::new();
    for device in &plan.devices {
        for (start, end) in device_runs(&pricing.table, pricing.zone, device, today)? {
            for (due_at, power) in [(start, true), (end, false)] {
                if due_at < effective || due_at > now {
                    continue;
                }
                let transition = Transition {
                    plan_id: plan.plan_id.clone(),
                    approved_by: plan.approved_by.clone(),
                    device_id: device.device_id.clone(),
                    due_at,
                    power,
                };
                if recorded(ledger, &transition)? {
                    continue;
                }
                if now - due_at > Duration::minutes(GRACE_MINUTES) {
                    insert(ledger, &transition, "missed", None, None, now)?;
                } else {
                    due.push(transition);
                }
            }
        }
    }
    due.sort_by_key(|transition| transition.due_at);
    Ok(due)
}

fn recorded(ledger: &Ledger, transition: &Transition) -> Result<bool, PlanError> {
    Ok(ledger
        .connection()
        .prepare(
            "SELECT 1 FROM energy_plan_actions
             WHERE plan_id = ?1 AND device_id = ?2 AND due_at = ?3 AND power = ?4",
        )?
        .exists(params![
            transition.plan_id,
            transition.device_id,
            stamp(transition.due_at),
            transition.power
        ])?)
}

/// Vloží záznam prechodu. `false`, keď už záznam je: o prechode sa rozhodlo.
fn insert(
    ledger: &Ledger,
    transition: &Transition,
    outcome: &str,
    reason: Option<&str>,
    command_id: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool, PlanError> {
    Ok(ledger.connection().execute(
        "INSERT OR IGNORE INTO energy_plan_actions
           (plan_id, device_id, due_at, power, outcome, reason, command_id, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            transition.plan_id,
            transition.device_id,
            stamp(transition.due_at),
            transition.power,
            outcome,
            reason,
            command_id,
            stamp(now)
        ],
    )? == 1)
}

/// Prechod sa nevykoná a záznam povie prečo.
pub fn skip(
    ledger: &Ledger,
    transition: &Transition,
    reason: &str,
    now: DateTime<Utc>,
) -> Result<(), PlanError> {
    insert(ledger, transition, "skipped", Some(reason), None, now)?;
    Ok(())
}

/// Rezervuje prechod pred odoslaním povelu. `false`: o prechode už rozhodol
/// iný beh a povel sa neposiela.
///
/// Záznam vzniká pred povelom. Keď Genesis spadne medzi nimi, prechod ostane
/// `pending` a druhýkrát sa neodošle; stav povelu ukáže ledger.
pub fn begin(
    ledger: &Ledger,
    transition: &Transition,
    command_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, PlanError> {
    insert(ledger, transition, "pending", None, Some(command_id), now)
}

/// Výsledok rezervovaného prechodu: `sent`, `skipped` s dôvodom alebo `unknown`.
pub fn finish(
    ledger: &Ledger,
    transition: &Transition,
    outcome: &str,
    reason: Option<&str>,
) -> Result<(), PlanError> {
    ledger.connection().execute(
        "UPDATE energy_plan_actions SET outcome = ?5, reason = ?6,
           command_id = CASE WHEN ?5 = 'skipped' THEN NULL ELSE command_id END
         WHERE plan_id = ?1 AND device_id = ?2 AND due_at = ?3 AND power = ?4",
        params![
            transition.plan_id,
            transition.device_id,
            stamp(transition.due_at),
            transition.power,
            outcome,
            reason
        ],
    )?;
    Ok(())
}

/// Záznamy prechodov sa mažú s rovnakou retenciou ako vzorky spotreby.
pub fn purge(ledger: &Ledger, now: DateTime<Utc>) -> Result<usize, PlanError> {
    Ok(ledger.connection().execute(
        "DELETE FROM energy_plan_actions WHERE due_at < ?1",
        [stamp(now - Duration::days(energy::RETENTION_DAYS))],
    )?)
}

/// Jeden beh v rozvrhu.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Run {
    pub power_on_at: String,
    pub power_off_at: String,
}

/// Rozvrh zariadenia na jeden plánovací deň.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DaySchedule {
    pub device_id: String,
    /// Deň, v ktorom plánovací deň začína (miestny čas).
    pub date: String,
    pub runs: Vec<Run>,
    pub average_price_per_kwh: Option<f64>,
    /// Prečo sa v ten deň nebude spúšťať: `not_enough_priced_hours` alebo
    /// `safety_critical` (citlivé zariadenie sa preskočí pri každom prechode).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<&'static str>,
}

/// Prechod a čo sa s ním stalo.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Action {
    pub device_id: String,
    pub due_at: String,
    pub power: bool,
    /// `sent`, `pending`, `skipped`, `missed` alebo `unknown`.
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_id: Option<String>,
    /// Stav povelu v ledgeri teraz, vrátane neskoršieho potvrdenia.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_status: Option<Status>,
    pub recorded_at: String,
}

fn actions(
    ledger: &Ledger,
    plan_id: &str,
    device_id: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<Action>, PlanError> {
    let mut statement = ledger.connection().prepare(
        "SELECT device_id, due_at, power, outcome, reason, command_id, recorded_at
         FROM energy_plan_actions
         WHERE plan_id = ?1 AND (?2 IS NULL OR device_id = ?2)
         ORDER BY due_at DESC, device_id, power
         LIMIT ?3",
    )?;
    let limit = limit.map(|limit| limit as i64).unwrap_or(-1);
    let rows = statement
        .query_map(params![plan_id, device_id, limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(
            |(device_id, due_at, power, outcome, reason, command_id, recorded_at)| {
                let command_status = match &command_id {
                    Some(command_id) => ledger.get(command_id)?.map(|snapshot| snapshot.status),
                    None => None,
                };
                Ok(Action {
                    device_id,
                    due_at,
                    power,
                    outcome,
                    reason,
                    command_id,
                    command_status,
                    recorded_at,
                })
            },
        )
        .collect()
}

/// Ako sa plán zariadenia naozaj vykonal.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Adherence {
    /// Všetky prechody, o ktorých sa rozhodlo.
    pub transitions: usize,
    /// Povel odoslaný a HA ho prijalo alebo zariadenie potvrdilo.
    pub confirmed: usize,
    /// Povel odoslaný, ale výsledok nie je potvrdený (`unknown`, `failed`,
    /// alebo ešte beží).
    pub unconfirmed: usize,
    pub skipped: usize,
    pub missed: usize,
}

fn adherence(actions: &[Action]) -> Adherence {
    let mut counts = Adherence {
        transitions: actions.len(),
        ..Adherence::default()
    };
    for action in actions {
        match action.outcome.as_str() {
            "skipped" => counts.skipped += 1,
            "missed" => counts.missed += 1,
            _ => match action.command_status {
                Some(Status::ProviderConfirmed | Status::DeviceConfirmed) => counts.confirmed += 1,
                _ => counts.unconfirmed += 1,
            },
        }
    }
    counts
}

/// Spotreba a cena v jednom období vyhodnotenia.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Period {
    pub from: String,
    pub to: String,
    pub kwh_per_day: f64,
    pub average_price_per_kwh: Option<f64>,
    pub cost_per_day: Option<f64>,
    pub coverage: f64,
    pub priced_share: f64,
}

fn period(baseline: Baseline, from: DateTime<Utc>, to: DateTime<Utc>) -> Period {
    Period {
        from: stamp(from),
        to: stamp(to),
        cost_per_day: baseline
            .average_price_per_kwh
            .map(|price| round(price * baseline.kwh_per_day, 4)),
        kwh_per_day: baseline.kwh_per_day,
        average_price_per_kwh: baseline.average_price_per_kwh,
        coverage: baseline.coverage,
        priced_share: baseline.priced_share,
    }
}

/// Vyhodnotenie plánu jedného zariadenia.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DeviceEvaluation {
    pub device_id: String,
    /// Senzor, z ktorého sa meria: počítadlo energie pred výkonom.
    pub sensor_id: Option<String>,
    /// Týždeň pred schválením.
    pub before: Option<Period>,
    /// Celé miestne dni od schválenia, najviac `EVALUATION_DAYS`. Kým neubehne
    /// prvý celý deň, nič.
    pub after: Option<Period>,
    /// Celé miestne dni po schválení, ktoré meranie pokrýva aspoň z polovice.
    pub days_measured: usize,
    /// Priemerná denná úspora na tej istej energii:
    /// `(cena pred − cena v deň) × kWh v deň`.
    pub savings_per_day: Option<f64>,
    /// Najmenšia a najväčšia denná úspora: rozptyl, nie interval spoľahlivosti.
    pub savings_per_day_min: Option<f64>,
    pub savings_per_day_max: Option<f64>,
    /// Zmena spotreby za deň (po − pred). Plán nesľubuje menej energie, toto
    /// je kontrola, že zariadenie nezačalo bežať inak.
    pub kwh_per_day_change: Option<f64>,
    /// Úspora, ktorú ukázal schválený náhľad.
    pub expected_savings_per_day: Option<f64>,
    pub adherence: Adherence,
    /// `measured`, `low` alebo `none`.
    pub confidence: &'static str,
    /// Čo istotu znižuje.
    pub limits: Vec<&'static str>,
}

/// Polnoc miestneho dňa v UTC. Keď ju zmena času preskočí, prvá platná hodina.
fn day_start(zone: Tz, date: NaiveDate) -> Option<DateTime<Utc>> {
    (0..3)
        .filter_map(|hour| date.and_hms_opt(hour, 0, 0))
        .find_map(|naive| zone.from_local_datetime(&naive).earliest())
        .map(|at| at.with_timezone(&Utc))
}

/// Porovná týždeň pred schválením s dňami po ňom.
///
/// Obe obdobia sa oceňujú **súčasnou** tarifou, takže rozdiel je iba z
/// presunu spotreby, nie zo zmeny cien. Keď sa tarifa po schválení zmenila,
/// úspora nie je to, čo domácnosť naozaj zaplatila, a vyhodnotenie to povie.
pub fn evaluate(
    ledger: &Ledger,
    plan: &Active,
    overview: &Overview,
    pricing: &Pricing,
    now: DateTime<Utc>,
) -> Result<Vec<DeviceEvaluation>, PlanError> {
    let before_from = plan.approved_at - Duration::days(7);
    let after_to = now.min(plan.approved_at + Duration::days(EVALUATION_DAYS));
    let other_plan_before: bool = ledger
        .connection()
        .prepare(
            "SELECT 1 FROM energy_plans
             WHERE plan_id <> ?1 AND approved_at < ?2 AND stopped_at > ?3",
        )?
        .exists(params![
            plan.plan_id,
            stamp(plan.approved_at),
            stamp(before_from)
        ])?;
    let mut evaluations = Vec::new();
    for device in &plan.devices {
        let device_actions = actions(ledger, &plan.plan_id, Some(&device.device_id), None)?;
        let adherence = adherence(&device_actions);
        let expected = plan.preview["devices"]
            .as_array()
            .and_then(|devices| {
                devices
                    .iter()
                    .find(|planned| planned["device_id"] == device.device_id.as_str())
            })
            .and_then(|planned| planned["savings_per_day"].as_f64());
        let sensor = overview
            .devices
            .iter()
            .find(|measured| measured.device_id == device.device_id)
            .and_then(|measured| {
                let counter = measured.sensors.iter().find(|sensor| {
                    sensor.sensor.kind == EnergyKind::Energy && sensor.sensor.cumulative
                });
                let power = measured
                    .sensors
                    .iter()
                    .find(|sensor| sensor.sensor.kind == EnergyKind::Power);
                counter.or(power)
            });
        let mut evaluation = DeviceEvaluation {
            device_id: device.device_id.clone(),
            sensor_id: sensor.map(|sensor| sensor.sensor.sensor_id.clone()),
            before: None,
            after: None,
            days_measured: 0,
            savings_per_day: None,
            savings_per_day_min: None,
            savings_per_day_max: None,
            kwh_per_day_change: None,
            expected_savings_per_day: expected,
            adherence,
            confidence: "none",
            limits: Vec::new(),
        };
        let Some(sensor) = sensor else {
            evaluation.limits.push("not_measured");
            evaluations.push(evaluation);
            continue;
        };
        let (kind, sensor_id) = (sensor.sensor.kind, sensor.sensor.sensor_id.as_str());
        let measure_between = |from, to| {
            measure(
                ledger,
                kind,
                sensor_id,
                &pricing.table,
                pricing.zone,
                from,
                to,
            )
        };
        let before = measure_between(before_from, plan.approved_at)?;

        // Celé miestne dni po schválení. Neúplný deň by spotrebu skreslil
        // podľa toho, či doň padol beh.
        let mut whole_days = Vec::new();
        let mut date = plan.approved_at.with_timezone(&pricing.zone).date_naive();
        while let Some(next) = date.succ_opt() {
            date = next;
            let (Some(start), Some(end)) = (
                day_start(pricing.zone, date),
                date.succ_opt()
                    .and_then(|next| day_start(pricing.zone, next)),
            ) else {
                break;
            };
            if end > after_to {
                break;
            }
            whole_days.push((start, end));
        }
        let after = match (whole_days.first(), whole_days.last()) {
            (Some(&(from, _)), Some(&(_, to))) => {
                measure_between(from, to)?.map(|measured| (measured, from, to))
            }
            _ => None,
        };

        // Denná úspora v každom dni, ktorý meranie pokrýva aspoň z polovice.
        let mut daily = Vec::new();
        if let Some(price_before) = before
            .as_ref()
            .and_then(|before| before.average_price_per_kwh)
        {
            for &(start, end) in &whole_days {
                if let Some(day) = measure_between(start, end)? {
                    if let (true, Some(price)) =
                        (day.coverage >= MIN_DAY_COVERAGE, day.average_price_per_kwh)
                    {
                        daily.push((price_before - price) * day.kwh_per_day);
                    }
                }
            }
        }
        evaluation.days_measured = daily.len();
        if !daily.is_empty() {
            let mean = daily.iter().sum::<f64>() / daily.len() as f64;
            evaluation.savings_per_day = Some(round(mean, 4));
            evaluation.savings_per_day_min =
                daily.iter().copied().reduce(f64::min).map(|v| round(v, 4));
            evaluation.savings_per_day_max =
                daily.iter().copied().reduce(f64::max).map(|v| round(v, 4));
        }
        if let (Some(before), Some((after, _, _))) = (&before, &after) {
            evaluation.kwh_per_day_change = Some(round(after.kwh_per_day - before.kwh_per_day, 4));
        }

        let limits = &mut evaluation.limits;
        match &before {
            None => limits.push("no_measurement_before"),
            Some(before) => {
                if before.coverage < 0.5 {
                    limits.push("before_coverage_low");
                }
                if before.priced_share < 0.9 {
                    limits.push("before_unpriced");
                }
            }
        }
        if other_plan_before {
            limits.push("another_plan_before");
        }
        if evaluation.days_measured < MIN_EVALUATION_DAYS {
            limits.push("few_days_after");
        }
        if after
            .as_ref()
            .is_some_and(|(after, _, _)| after.priced_share < 0.9)
        {
            limits.push("after_unpriced");
        }
        if pricing.tariff_since > plan.approved_at {
            limits.push("tariff_changed_after_approval");
        }
        let adherence = &evaluation.adherence;
        if adherence.skipped + adherence.missed + adherence.unconfirmed > 0 {
            limits.push("plan_not_followed");
        }
        evaluation.confidence = match (&evaluation.savings_per_day, limits.is_empty()) {
            (None, _) => "none",
            (Some(_), true) => "measured",
            (Some(_), false) => "low",
        };
        evaluation.before = before.map(|baseline| period(baseline, before_from, plan.approved_at));
        evaluation.after = after.map(|(measured, from, to)| period(measured, from, to));
        evaluations.push(evaluation);
    }
    Ok(evaluations)
}

/// Rozvrh na dnešný a zajtrajší plánovací deň.
pub fn schedule(
    plan: &Active,
    pricing: &Pricing,
    sensitive: &[String],
    now: DateTime<Utc>,
) -> Result<Vec<DaySchedule>, PlanError> {
    let today = now.with_timezone(&pricing.zone).date_naive();
    let mut days = Vec::new();
    for device in &plan.devices {
        let allowed = window(device)?;
        for offset in 0..=1 {
            let date = today + Duration::days(offset);
            let slots = day_slots(
                &pricing.table,
                pricing.zone,
                date,
                allowed,
                device.run_hours_per_day as usize,
            );
            let unavailable = if sensitive.contains(&device.device_id) {
                Some("safety_critical")
            } else if slots.is_none() {
                Some("not_enough_priced_hours")
            } else {
                None
            };
            let slots = slots.unwrap_or_default();
            days.push(DaySchedule {
                device_id: device.device_id.clone(),
                date: date.to_string(),
                runs: runs(slots.iter().map(|(at, _)| *at).collect())
                    .into_iter()
                    .map(|(on, off)| Run {
                        power_on_at: local(on, pricing.zone),
                        power_off_at: local(off, pricing.zone),
                    })
                    .collect(),
                average_price_per_kwh: (!slots.is_empty()).then(|| {
                    round(
                        slots.iter().map(|(_, price)| price).sum::<f64>() / slots.len() as f64,
                        4,
                    )
                }),
                unavailable,
            });
        }
    }
    Ok(days)
}

/// Čo vlastník vidí o platnom pláne.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PlanView {
    pub plan_id: String,
    pub approved_at: String,
    pub approved_by: String,
    pub devices: Vec<FlexibleDevice>,
    /// Náhľad, ktorý vlastník schválil.
    pub approved_preview: Value,
    pub time_zone: Option<String>,
    pub grace_minutes: i64,
    /// Dnešný a zajtrajší plánovací deň. Prázdny, keď chýba tarifa alebo
    /// časové pásmo; dôvod je v `schedule_unavailable`.
    pub schedule: Vec<DaySchedule>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_unavailable: Option<&'static str>,
    /// Posledné prechody, najnovší prvý.
    pub actions: Vec<Action>,
    pub evaluation: Vec<DeviceEvaluation>,
}

pub fn view(
    ledger: &Ledger,
    plan: Active,
    overview: &Overview,
    pricing: Option<&Pricing>,
    sensitive: &[String],
    now: DateTime<Utc>,
) -> Result<PlanView, PlanError> {
    let (schedule, evaluation, unavailable) = match pricing {
        Some(pricing) => (
            schedule(&plan, pricing, sensitive, now)?,
            evaluate(ledger, &plan, overview, pricing, now)?,
            None,
        ),
        None => (Vec::new(), Vec::new(), Some("tariff_or_time_zone_missing")),
    };
    Ok(PlanView {
        actions: actions(ledger, &plan.plan_id, None, Some(ACTIONS_SHOWN))?,
        plan_id: plan.plan_id,
        approved_at: stamp(plan.approved_at),
        approved_by: plan.approved_by,
        devices: plan.devices,
        approved_preview: plan.preview,
        time_zone: pricing.map(|pricing| pricing.zone.name().to_owned()),
        grace_minutes: GRACE_MINUTES,
        schedule,
        schedule_unavailable: unavailable,
        evaluation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        energy_plan::{store, Period as TariffPeriod, PreviewRequest, Tariff},
        ha::{Availability, Device, EnergyReading, RegistrySnapshot, StateSource},
    };
    use chrono::Timelike;

    const HOME: &str = "pilot-home";
    /// Pondelok. Schválenie plánu v testoch.
    const APPROVED: &str = "2026-12-07T12:30:00Z";

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn tariff_period(name: &str, price: f64, from: &str, to: &str) -> TariffPeriod {
        TariffPeriod {
            name: name.to_owned(),
            price_per_kwh: price,
            days: (1..=7).collect(),
            from: from.to_owned(),
            to: to.to_owned(),
        }
    }

    fn two_rate() -> Tariff {
        Tariff {
            currency: "EUR".to_owned(),
            periods: vec![
                tariff_period("nízka", 0.10, "22:00", "06:00"),
                tariff_period("vysoká", 0.20, "06:00", "22:00"),
            ],
        }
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
            received_at: APPROVED.to_owned(),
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

    const SENSITIVE: &[&str] = &["ha:switch.heater"];

    fn sensitive() -> Vec<String> {
        SENSITIVE.iter().map(|id| (*id).to_owned()).collect()
    }

    /// Bojler s meraním výkonu: pred schválením beží 2 kW od 10:00 do 13:00
    /// UTC (vysoká tarifa), po ňom od 00:00 do 03:00 (nízka). Časové pásmo UTC.
    fn home(until: DateTime<Utc>) -> Home {
        let ledger = Ledger::open(":memory:").unwrap();
        store(
            &ledger,
            HOME,
            two_rate(),
            "owner",
            at(APPROVED) - Duration::days(8),
        )
        .unwrap();
        let mut registry = RegistrySnapshot {
            time_zone: Some("UTC".to_owned()),
            ..Default::default()
        };
        for (id, hardware) in [
            ("ha:switch.boiler", "ha:hw-boiler"),
            ("ha:switch.heater", "ha:hw-heater"),
        ] {
            registry
                .hardware_ref_of_device
                .insert(id.to_owned(), hardware.to_owned());
        }
        for (sensor, hardware) in [
            ("ha:sensor.boiler_power", "ha:hw-boiler"),
            ("ha:sensor.heater_power", "ha:hw-heater"),
        ] {
            registry
                .hardware_ref_of_sensor
                .insert(sensor.to_owned(), hardware.to_owned());
        }
        let mut t = at(APPROVED) - Duration::days(8);
        while t <= until {
            let running = if t < at(APPROVED) {
                (10..13).contains(&t.hour())
            } else {
                t.hour() < 3
            };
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
            devices: vec![device("ha:switch.boiler"), device("ha:switch.heater")],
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

    fn approve_at(
        home: &Home,
        devices: Vec<FlexibleDevice>,
        now: DateTime<Utc>,
    ) -> Result<String, PlanError> {
        let preview = energy_plan::preview(
            &home.ledger,
            HOME,
            &PreviewRequest {
                devices: devices.clone(),
            },
            &home.devices,
            &home.readings,
            &home.registry,
            &sensitive(),
            now,
        )?;
        approve(&home.ledger, HOME, &devices, &preview, "owner", now)
    }

    fn pricing_of(home: &Home) -> Pricing {
        pricing(&home.ledger, HOME, home.registry.time_zone.as_deref())
            .unwrap()
            .unwrap()
    }

    #[test]
    fn only_a_fully_planned_preview_is_approved_and_a_new_plan_replaces_the_old() {
        let home = home(at(APPROVED));
        assert!(matches!(
            approve_at(
                &home,
                vec![
                    flexible("ha:switch.boiler", 3),
                    flexible("ha:switch.heater", 2)
                ],
                at(APPROVED)
            ),
            Err(PlanError::NotApprovable(detail)) if detail == "ha:switch.heater: safety_critical"
        ));
        assert_eq!(active(&home.ledger, HOME).unwrap(), None);

        let first = approve_at(&home, vec![flexible("ha:switch.boiler", 3)], at(APPROVED)).unwrap();
        let second = approve_at(
            &home,
            vec![flexible("ha:switch.boiler", 2)],
            at(APPROVED) + Duration::minutes(1),
        )
        .unwrap();
        let plan = active(&home.ledger, HOME).unwrap().unwrap();
        assert_eq!(plan.plan_id, second);
        assert_eq!(plan.devices[0].run_hours_per_day, 2);
        assert_eq!(plan.preview["preview"], true);
        let reason: String = home
            .ledger
            .connection()
            .query_row(
                "SELECT stop_reason FROM energy_plans WHERE plan_id = ?1",
                [&first],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reason, "replaced");

        assert_eq!(
            stop(
                &home.ledger,
                HOME,
                "owner",
                at(APPROVED) + Duration::minutes(2)
            )
            .unwrap(),
            second
        );
        assert_eq!(active(&home.ledger, HOME).unwrap(), None);
        assert_eq!(
            stop(
                &home.ledger,
                HOME,
                "owner",
                at(APPROVED) + Duration::minutes(3)
            ),
            Err(PlanError::NoPlan)
        );
    }

    #[test]
    fn each_transition_is_decided_once_and_a_late_one_is_missed_not_run() {
        let home = home(at(APPROVED));
        let plan_id =
            approve_at(&home, vec![flexible("ha:switch.boiler", 3)], at(APPROVED)).unwrap();
        let pricing = pricing_of(&home);

        // Dnešný beh 00:00–03:00 bol pred schválením a nevykoná sa ani ako
        // vynechaný. Zajtrajší sa zapne o polnoci.
        let due_now = due(&home.ledger, HOME, &pricing, at("2026-12-08T00:05:00Z")).unwrap();
        assert_eq!(
            due_now,
            [Transition {
                plan_id: plan_id.clone(),
                approved_by: "owner".to_owned(),
                device_id: "ha:switch.boiler".to_owned(),
                due_at: at("2026-12-08T00:00:00Z"),
                power: true,
            }]
        );
        let on = &due_now[0];
        assert_eq!(
            on.idempotency_key(),
            format!("{plan_id}:ha:switch.boiler:2026-12-08T00:00:00Z:on")
        );
        assert!(begin(&home.ledger, on, "cmd:1", at("2026-12-08T00:05:00Z")).unwrap());
        assert!(!begin(&home.ledger, on, "cmd:2", at("2026-12-08T00:05:30Z")).unwrap());
        finish(&home.ledger, on, "sent", None).unwrap();
        assert!(
            due(&home.ledger, HOME, &pricing, at("2026-12-08T00:06:00Z"))
                .unwrap()
                .is_empty()
        );

        // Vypnutie o 03:00, keď Genesis prišla až o 03:30: nevykoná sa.
        assert!(
            due(&home.ledger, HOME, &pricing, at("2026-12-08T03:30:00Z"))
                .unwrap()
                .is_empty()
        );
        let recorded = actions(&home.ledger, &plan_id, None, None).unwrap();
        let summary: Vec<_> = recorded
            .iter()
            .map(|action| {
                (
                    action.due_at.as_str(),
                    action.power,
                    action.outcome.as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("2026-12-08T03:00:00Z", false, "missed"),
                ("2026-12-08T00:00:00Z", true, "sent"),
            ]
        );
        // Povel `cmd:1` v ledgeri nie je, takže jeho stav nie je známy.
        assert_eq!(recorded[1].command_status, None);
        let counts = adherence(&recorded);
        assert_eq!(
            (counts.transitions, counts.missed, counts.unconfirmed),
            (2, 1, 1)
        );
    }

    #[test]
    fn skipped_transitions_keep_their_reason_and_a_new_tariff_does_not_invent_missed_hours() {
        let home = home(at(APPROVED));
        let plan_id =
            approve_at(&home, vec![flexible("ha:switch.boiler", 3)], at(APPROVED)).unwrap();
        let pricing = pricing_of(&home);
        let on = due(&home.ledger, HOME, &pricing, at("2026-12-08T00:00:30Z")).unwrap();
        skip(
            &home.ledger,
            &on[0],
            "safety_critical",
            at("2026-12-08T00:00:30Z"),
        )
        .unwrap();
        let recorded = actions(&home.ledger, &plan_id, None, None).unwrap();
        assert_eq!(recorded[0].outcome, "skipped");
        assert_eq!(recorded[0].reason.as_deref(), Some("safety_critical"));

        // Nová tarifa o 00:30 v utorok: utorňajšie behy pred ňou sa neberú.
        let night_from_one = Tariff {
            periods: vec![
                tariff_period("nízka", 0.10, "01:00", "06:00"),
                tariff_period("vysoká", 0.20, "06:00", "01:00"),
            ],
            ..two_rate()
        };
        store(
            &home.ledger,
            HOME,
            night_from_one,
            "owner",
            at("2026-12-09T00:30:00Z"),
        )
        .unwrap();
        let pricing = pricing_of(&home);
        let due_now = due(&home.ledger, HOME, &pricing, at("2026-12-09T01:00:00Z")).unwrap();
        assert_eq!(due_now.len(), 1);
        assert_eq!(due_now[0].due_at, at("2026-12-09T01:00:00Z"));
        assert!(actions(&home.ledger, &plan_id, None, None)
            .unwrap()
            .iter()
            .all(|action| !action.due_at.starts_with("2026-12-09T00")));
    }

    #[test]
    fn the_evaluation_compares_the_week_before_with_whole_days_after() {
        let now = at("2026-12-11T06:00:00Z");
        let home = home(now);
        approve_at(&home, vec![flexible("ha:switch.boiler", 3)], at(APPROVED)).unwrap();
        let plan = active(&home.ledger, HOME).unwrap().unwrap();
        let overview = energy::overview(
            &home.ledger,
            &home.devices,
            &home.readings,
            &home.registry,
            &sensitive(),
            now,
        )
        .unwrap();
        let pricing = pricing_of(&home);
        let evaluation = evaluate(&home.ledger, &plan, &overview, &pricing, now).unwrap();
        let boiler = &evaluation[0];
        assert_eq!(boiler.sensor_id.as_deref(), Some("ha:sensor.boiler_power"));
        let before = boiler.before.as_ref().unwrap();
        assert_eq!(before.average_price_per_kwh, Some(0.2));
        assert_eq!(before.coverage, 1.0);
        let after = boiler.after.as_ref().unwrap();
        assert_eq!(after.average_price_per_kwh, Some(0.1));
        assert_eq!(
            (after.from.as_str(), after.to.as_str()),
            ("2026-12-08T00:00:00Z", "2026-12-11T00:00:00Z")
        );
        // 8., 9. a 10. decembra; 11. ešte nie je celý.
        assert_eq!(boiler.days_measured, 3);
        // Tých istých 6 kWh denne o 0,10 €/kWh lacnejšie.
        assert_eq!(boiler.savings_per_day, Some(0.6));
        assert_eq!(boiler.savings_per_day_min, Some(0.6));
        assert_eq!(boiler.savings_per_day_max, Some(0.6));
        assert!(boiler.kwh_per_day_change.unwrap().abs() < 0.1);
        assert_eq!(boiler.expected_savings_per_day, Some(0.6));
        assert_eq!(boiler.limits, Vec::<&str>::new());
        assert_eq!(boiler.confidence, "measured");

        // Prechody, ktoré sa nevykonali, istotu znížia.
        due(&home.ledger, HOME, &pricing, now).unwrap();
        let evaluation = evaluate(&home.ledger, &plan, &overview, &pricing, now).unwrap();
        assert!(evaluation[0].adherence.missed > 0);
        assert_eq!(evaluation[0].limits, ["plan_not_followed"]);
        assert_eq!(evaluation[0].confidence, "low");
    }

    #[test]
    fn a_fresh_plan_says_it_has_too_few_days_and_the_schedule_shows_local_runs() {
        let now = at(APPROVED) + Duration::hours(2);
        let mut home = home(now);
        home.registry.time_zone = Some("Europe/Bratislava".to_owned());
        let mut night = flexible("ha:switch.boiler", 2);
        night.allowed_from = Some("22:00".to_owned());
        night.allowed_to = Some("06:00".to_owned());
        approve_at(&home, vec![night], at(APPROVED)).unwrap();
        let plan = active(&home.ledger, HOME).unwrap().unwrap();
        let pricing = pricing_of(&home);
        let days = schedule(&plan, &pricing, &sensitive(), now).unwrap();
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].date, "2026-12-07");
        assert_eq!(
            days[0].runs,
            [Run {
                power_on_at: "2026-12-07T22:00:00+01:00".to_owned(),
                power_off_at: "2026-12-08T00:00:00+01:00".to_owned(),
            }]
        );
        assert_eq!(days[0].average_price_per_kwh, Some(0.1));
        assert_eq!(days[0].unavailable, None);

        let overview = energy::overview(
            &home.ledger,
            &home.devices,
            &home.readings,
            &home.registry,
            &sensitive(),
            now,
        )
        .unwrap();
        let view = view(
            &home.ledger,
            plan,
            &overview,
            Some(&pricing),
            &sensitive(),
            now,
        )
        .unwrap();
        assert_eq!(view.time_zone.as_deref(), Some("Europe/Bratislava"));
        assert_eq!(view.evaluation[0].days_measured, 0);
        assert_eq!(view.evaluation[0].after, None);
        assert_eq!(view.evaluation[0].savings_per_day, None);
        assert_eq!(view.evaluation[0].confidence, "none");
        assert!(view.evaluation[0].limits.contains(&"few_days_after"));
    }
}
