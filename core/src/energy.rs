//! ELYSIUM-497: meranie spotreby, na ktorom stojí energetický plán.
//!
//! Plán, ktorý sľubuje úsporu, musí vedieť, koľko zariadenie naozaj spotrebuje,
//! a priznať, koľko z toho je odhad. Tento modul preto robí tri veci:
//!
//! * každých päť minút uloží poslednú hodnotu senzorov výkonu a energie z HA,
//! * zo vzoriek spočíta spotrebu za obdobie a povie, akú časť obdobia meranie
//!   naozaj pokrýva,
//! * priradí senzory k ovládateľným zariadeniam cez register HA a označí
//!   citlivé zariadenia, ktoré plán nikdy automaticky neobmedzí.
//!
//! Spotreba sa nikdy nedopĺňa tam, kde meranie chýba. Medzera v dátach sa
//! prejaví nižším `coverage`, nie vymysleným číslom.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::params;
use serde::Serialize;

use crate::{
    ha::{Availability, Device, EnergyKind, EnergyReading, RegistrySnapshot},
    ledger::{Ledger, LedgerError},
};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS energy_samples (
       sensor_id TEXT NOT NULL,
       kind TEXT NOT NULL,
       value REAL NOT NULL,
       sampled_at TEXT NOT NULL,
       observed_at TEXT,
       PRIMARY KEY (sensor_id, sampled_at)
     );
     CREATE INDEX IF NOT EXISTS energy_samples_time ON energy_samples(sampled_at);";

/// Ako často sa ukladá vzorka.
pub const SAMPLE_EVERY_SECONDS: u64 = 300;

/// Ako dlho sa vzorky držia. Spotreba prezrádza, kedy je niekto doma, takže
/// sa neuchováva dlhšie, než plán a jeho vyhodnotenie potrebujú.
pub const RETENTION_DAYS: i64 = 35;

/// Dlhšia medzera medzi vzorkami výkonu sa neintegruje. Výkon v nej mohol byť
/// akýkoľvek a priemer dvoch koncov by bol vymyslené číslo.
pub(crate) const MAX_GAP_SECONDS: i64 = 15 * 60;

/// Od tohto pokrytia sa spotreba berie ako úplná.
const COMPLETE_COVERAGE: f64 = 0.95;

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn kind_name(kind: EnergyKind) -> &'static str {
    match kind {
        EnergyKind::Power => "power",
        EnergyKind::Energy => "energy",
    }
}

/// Uloží vzorku každého dostupného senzora. Vráti počet nových vzoriek.
///
/// Senzor bez hodnoty alebo mimo spojenia sa vynechá: jeho posledné číslo by
/// tvrdilo, že sa nič nezmenilo, a to nevieme.
pub fn record(
    ledger: &Ledger,
    readings: &[EnergyReading],
    now: DateTime<Utc>,
) -> Result<usize, LedgerError> {
    let sampled_at = stamp(now);
    let mut written = 0;
    for reading in readings {
        let (Some(value), Availability::Online) = (reading.value, &reading.availability) else {
            continue;
        };
        written += ledger.connection().execute(
            "INSERT OR IGNORE INTO energy_samples (sensor_id, kind, value, sampled_at, observed_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                reading.sensor_id,
                kind_name(reading.kind),
                value,
                sampled_at,
                reading.observed_at
            ],
        )?;
    }
    Ok(written)
}

/// Zmaže vzorky staršie ako retencia.
pub fn purge(ledger: &Ledger, now: DateTime<Utc>) -> Result<usize, LedgerError> {
    Ok(ledger.connection().execute(
        "DELETE FROM energy_samples WHERE sampled_at < ?1",
        [stamp(now - Duration::days(RETENTION_DAYS))],
    )?)
}

/// Spotreba za obdobie a to, nakoľko jej možno veriť.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Consumption {
    /// kWh v pokrytej časti obdobia. `None`, keď sa nedá spočítať nič.
    pub kwh: Option<f64>,
    /// Podiel obdobia, ktorý meranie pokrýva, 0 až 1.
    pub coverage: f64,
    /// Pokrytie aspoň 95 %.
    pub complete: bool,
    /// `energy_counter` (rozdiel počítadla) alebo `power_integration`
    /// (súčet výkonu v čase).
    pub method: &'static str,
    pub samples: usize,
    /// Pri výkone medzery dlhšie ako 15 minút, ktoré sa neintegrovali.
    pub gaps: usize,
    /// Pri počítadle návraty na nižšiu hodnotu (výmena alebo reset senzora).
    pub resets: usize,
}

/// Spotreba senzora medzi `from` a `to`.
pub fn consumption(
    ledger: &Ledger,
    sensor_id: &str,
    kind: EnergyKind,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Consumption, LedgerError> {
    let samples = samples(ledger, sensor_id, from, to)?;
    Ok(integrate(kind, &samples, (to - from).num_seconds()))
}

/// Vzorky senzora v čase, najstaršia prvá.
pub(crate) fn samples(
    ledger: &Ledger,
    sensor_id: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Vec<(f64, DateTime<Utc>)>, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT value, sampled_at FROM energy_samples
         WHERE sensor_id = ?1 AND sampled_at >= ?2 AND sampled_at <= ?3
         ORDER BY sampled_at",
    )?;
    let samples = statement
        .query_map(params![sensor_id, stamp(from), stamp(to)], |row| {
            Ok((row.get::<_, f64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter_map(|(value, at)| {
            DateTime::parse_from_rfc3339(&at)
                .ok()
                .map(|at| (value, at.with_timezone(&Utc)))
        })
        .collect::<Vec<_>>();
    Ok(samples)
}

fn integrate(kind: EnergyKind, samples: &[(f64, DateTime<Utc>)], window: i64) -> Consumption {
    let mut covered = 0i64;
    let mut kwh = 0.0;
    let mut gaps = 0;
    let mut resets = 0;
    for pair in samples.windows(2) {
        let ((before, start), (after, end)) = (pair[0], pair[1]);
        let seconds = (end - start).num_seconds();
        match kind {
            // Počítadlo meria aj medzi vzorkami, takže medzera v ňom nevadí.
            EnergyKind::Energy => {
                covered += seconds;
                if after >= before {
                    kwh += after - before;
                } else {
                    // Po resete počítadlo začína od nuly; čo nameralo dovtedy,
                    // je spodná hranica spotreby v tomto úseku.
                    resets += 1;
                    kwh += after;
                }
            }
            EnergyKind::Power => {
                if seconds > MAX_GAP_SECONDS {
                    gaps += 1;
                    continue;
                }
                covered += seconds;
                kwh += (before + after) / 2.0 * seconds as f64 / 3_600_000.0;
            }
        }
    }
    let coverage = if window > 0 {
        (covered as f64 / window as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    Consumption {
        kwh: (covered > 0).then(|| (kwh * 10_000.0).round() / 10_000.0),
        coverage: (coverage * 1000.0).round() / 1000.0,
        complete: coverage >= COMPLETE_COVERAGE,
        method: match kind {
            EnergyKind::Energy => "energy_counter",
            EnergyKind::Power => "power_integration",
        },
        samples: samples.len(),
        gaps,
        resets,
    }
}

/// Spotreba jedného senzora za posledných 24 hodín a 7 dní.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Measured {
    pub sensor: EnergyReading,
    pub last_24h: Consumption,
    pub last_7d: Consumption,
}

/// Ovládateľné zariadenie a jeho meranie.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DeviceEnergy {
    pub device_id: String,
    pub name: String,
    /// Citlivé zariadenie (`GENESIS_SENSITIVE_DEVICES`). Energetický plán ho
    /// nikdy automaticky neobmedzí.
    pub safety_critical: bool,
    /// Senzory toho istého zariadenia v registri HA. Prvý je ten, podľa
    /// ktorého sa počíta spotreba: počítadlo energie pred výkonom.
    pub sensors: Vec<Measured>,
}

/// Senzor, ktorý sa nedá priradiť práve jednému ovládateľnému zariadeniu.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Unassigned {
    #[serde(flatten)]
    pub measured: Measured,
    /// `no_registry_device`, `no_controllable_device` alebo
    /// `shared_by_several_devices`.
    pub reason: &'static str,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Overview {
    pub generated_at: String,
    pub sample_every_seconds: u64,
    pub retention_days: i64,
    pub devices: Vec<DeviceEnergy>,
    pub unassigned: Vec<Unassigned>,
    /// Registre HA sa nedali prečítať celé, takže priradenie môže chýbať.
    pub registry_partial: bool,
}

fn measured(
    ledger: &Ledger,
    sensor: &EnergyReading,
    now: DateTime<Utc>,
) -> Result<Measured, LedgerError> {
    Ok(Measured {
        sensor: sensor.clone(),
        last_24h: consumption(
            ledger,
            &sensor.sensor_id,
            sensor.kind,
            now - Duration::hours(24),
            now,
        )?,
        last_7d: consumption(
            ledger,
            &sensor.sensor_id,
            sensor.kind,
            now - Duration::days(7),
            now,
        )?,
    })
}

/// Spotreba podľa zariadení, s neistotou a s nepriradenými senzormi zvlášť.
pub fn overview(
    ledger: &Ledger,
    devices: &[Device],
    readings: &[EnergyReading],
    registry: &RegistrySnapshot,
    sensitive: &[String],
    now: DateTime<Utc>,
) -> Result<Overview, LedgerError> {
    let mut endpoints_of_hardware: BTreeMap<&str, Vec<&Device>> = BTreeMap::new();
    for device in devices {
        if let Some(hardware) = registry.hardware_ref_of_device.get(&device.device_id) {
            endpoints_of_hardware
                .entry(hardware.as_str())
                .or_default()
                .push(device);
        }
    }
    let mut sensors_of_device: BTreeMap<&str, Vec<&EnergyReading>> = BTreeMap::new();
    let mut unassigned = Vec::new();
    for reading in readings {
        let reason = match registry.hardware_ref_of_sensor.get(&reading.sensor_id) {
            None => Some("no_registry_device"),
            Some(hardware) => match endpoints_of_hardware.get(hardware.as_str()) {
                None => Some("no_controllable_device"),
                Some(endpoints) if endpoints.len() > 1 => Some("shared_by_several_devices"),
                Some(endpoints) => {
                    sensors_of_device
                        .entry(endpoints[0].device_id.as_str())
                        .or_default()
                        .push(reading);
                    None
                }
            },
        };
        if let Some(reason) = reason {
            unassigned.push(Unassigned {
                measured: measured(ledger, reading, now)?,
                reason,
            });
        }
    }

    let mut result = Vec::new();
    for device in devices {
        let mut sensors = sensors_of_device
            .remove(device.device_id.as_str())
            .unwrap_or_default();
        // Počítadlo energie meria aj medzi vzorkami, preto má prednosť.
        sensors.sort_by_key(|reading| {
            (
                !(reading.kind == EnergyKind::Energy && reading.cumulative),
                reading.sensor_id.clone(),
            )
        });
        result.push(DeviceEnergy {
            device_id: device.device_id.clone(),
            name: device.name.clone(),
            safety_critical: sensitive.contains(&device.device_id),
            sensors: sensors
                .into_iter()
                .map(|reading| measured(ledger, reading, now))
                .collect::<Result<_, _>>()?,
        });
    }
    result.sort_by(|left, right| left.device_id.cmp(&right.device_id));
    unassigned.sort_by(|left, right| {
        left.measured
            .sensor
            .sensor_id
            .cmp(&right.measured.sensor.sensor_id)
    });
    Ok(Overview {
        generated_at: stamp(now),
        sample_every_seconds: SAMPLE_EVERY_SECONDS,
        retention_days: RETENTION_DAYS,
        devices: result,
        unassigned,
        registry_partial: registry.partial,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ha::StateSource;

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn reading(sensor: &str, kind: EnergyKind, value: f64) -> EnergyReading {
        EnergyReading {
            sensor_id: sensor.to_owned(),
            name: sensor.to_owned(),
            kind,
            value: Some(value),
            cumulative: kind == EnergyKind::Energy,
            observed_at: None,
            availability: Availability::Online,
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
            power: Some(true),
            observed_at: None,
            received_at: "2026-12-07T10:00:00Z".to_owned(),
            state_source: StateSource::HaSnapshot,
            availability: Availability::Online,
        }
    }

    /// Vzorky každých päť minút od `start`.
    fn sample_every_five_minutes(
        ledger: &Ledger,
        sensor: &str,
        kind: EnergyKind,
        start: &str,
        values: &[f64],
    ) {
        for (index, value) in values.iter().enumerate() {
            let now = at(start) + Duration::minutes(5 * index as i64);
            record(ledger, &[reading(sensor, kind, *value)], now).unwrap();
        }
    }

    #[test]
    fn an_energy_counter_is_the_difference_and_survives_a_reset() {
        let ledger = Ledger::open(":memory:").unwrap();
        // 10.0 → 10.5 → reset na 0.2 → 0.4: 0.5 + 0.2 + 0.2 = 0.9 kWh.
        sample_every_five_minutes(
            &ledger,
            "ha:sensor.plug_energy",
            EnergyKind::Energy,
            "2026-12-07T10:00:00Z",
            &[10.0, 10.5, 0.2, 0.4],
        );
        let result = consumption(
            &ledger,
            "ha:sensor.plug_energy",
            EnergyKind::Energy,
            at("2026-12-07T10:00:00Z"),
            at("2026-12-07T10:15:00Z"),
        )
        .unwrap();
        assert_eq!(result.kwh, Some(0.9));
        assert_eq!(result.resets, 1);
        assert_eq!(result.coverage, 1.0);
        assert!(result.complete);
        assert_eq!(result.method, "energy_counter");
    }

    #[test]
    fn power_is_integrated_only_where_samples_are_close_enough() {
        let ledger = Ledger::open(":memory:").unwrap();
        // 1000 W počas 10 minút = 1/6 kWh.
        sample_every_five_minutes(
            &ledger,
            "ha:sensor.heater_power",
            EnergyKind::Power,
            "2026-12-07T10:00:00Z",
            &[1000.0, 1000.0, 1000.0],
        );
        // Po hodine bez vzorky ďalšia: medzera sa neintegruje.
        record(
            &ledger,
            &[reading("ha:sensor.heater_power", EnergyKind::Power, 3000.0)],
            at("2026-12-07T11:10:00Z"),
        )
        .unwrap();
        let result = consumption(
            &ledger,
            "ha:sensor.heater_power",
            EnergyKind::Power,
            at("2026-12-07T10:00:00Z"),
            at("2026-12-07T11:10:00Z"),
        )
        .unwrap();
        assert_eq!(result.kwh, Some(0.1667));
        assert_eq!(result.gaps, 1);
        // 10 z 70 minút je zmeraných; zvyšok sa netvári ako nula.
        assert_eq!(result.coverage, 0.143);
        assert!(!result.complete);
    }

    #[test]
    fn no_samples_is_no_number_not_zero() {
        let ledger = Ledger::open(":memory:").unwrap();
        let result = consumption(
            &ledger,
            "ha:sensor.none",
            EnergyKind::Power,
            at("2026-12-07T10:00:00Z"),
            at("2026-12-07T11:00:00Z"),
        )
        .unwrap();
        assert_eq!(result.kwh, None);
        assert_eq!(result.coverage, 0.0);
    }

    #[test]
    fn an_offline_sensor_is_not_sampled_and_old_samples_expire() {
        let ledger = Ledger::open(":memory:").unwrap();
        let mut offline = reading("ha:sensor.plug_power", EnergyKind::Power, 50.0);
        offline.availability = Availability::Unknown;
        assert_eq!(
            record(&ledger, &[offline], at("2026-12-07T10:00:00Z")).unwrap(),
            0
        );
        let online = reading("ha:sensor.plug_power", EnergyKind::Power, 50.0);
        record(&ledger, &[online.clone()], at("2026-10-01T10:00:00Z")).unwrap();
        record(&ledger, &[online], at("2026-12-07T10:00:00Z")).unwrap();
        assert_eq!(purge(&ledger, at("2026-12-07T10:00:00Z")).unwrap(), 1);
    }

    #[test]
    fn sensors_join_the_one_device_they_measure_and_shared_ones_stay_apart() {
        let ledger = Ledger::open(":memory:").unwrap();
        let devices = [
            device("ha:switch.boiler"),
            device("ha:switch.strip_1"),
            device("ha:switch.strip_2"),
        ];
        let readings = [
            reading("ha:sensor.boiler_power", EnergyKind::Power, 2000.0),
            reading("ha:sensor.boiler_energy", EnergyKind::Energy, 12.5),
            reading("ha:sensor.strip_power", EnergyKind::Power, 40.0),
            reading("ha:sensor.house_power", EnergyKind::Power, 900.0),
        ];
        let mut registry = RegistrySnapshot::default();
        for (endpoint, hardware) in [
            ("ha:switch.boiler", "ha:hw-boiler"),
            ("ha:switch.strip_1", "ha:hw-strip"),
            ("ha:switch.strip_2", "ha:hw-strip"),
        ] {
            registry
                .hardware_ref_of_device
                .insert(endpoint.to_owned(), hardware.to_owned());
        }
        for (sensor, hardware) in [
            ("ha:sensor.boiler_power", "ha:hw-boiler"),
            ("ha:sensor.boiler_energy", "ha:hw-boiler"),
            ("ha:sensor.strip_power", "ha:hw-strip"),
        ] {
            registry
                .hardware_ref_of_sensor
                .insert(sensor.to_owned(), hardware.to_owned());
        }

        let view = overview(
            &ledger,
            &devices,
            &readings,
            &registry,
            &["ha:switch.boiler".to_owned()],
            at("2026-12-07T10:00:00Z"),
        )
        .unwrap();
        let boiler = &view.devices[0];
        assert_eq!(boiler.device_id, "ha:switch.boiler");
        assert!(
            boiler.safety_critical,
            "a sensitive device is never restricted"
        );
        let ids: Vec<_> = boiler
            .sensors
            .iter()
            .map(|measured| measured.sensor.sensor_id.as_str())
            .collect();
        // Počítadlo energie je prvé, výkon druhý.
        assert_eq!(ids, ["ha:sensor.boiler_energy", "ha:sensor.boiler_power"]);
        assert!(view.devices[1].sensors.is_empty());

        let reasons: Vec<_> = view
            .unassigned
            .iter()
            .map(|item| (item.measured.sensor.sensor_id.as_str(), item.reason))
            .collect();
        assert_eq!(
            reasons,
            [
                ("ha:sensor.house_power", "no_registry_device"),
                ("ha:sensor.strip_power", "shared_by_several_devices"),
            ]
        );
    }
}
