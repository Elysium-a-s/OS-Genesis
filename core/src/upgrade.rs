//! ELYSIUM-483: aktualizácia, návrat na staršiu verziu a obnova zo zálohy.
//!
//! Celý stav Genesis je jeden SQLite súbor, takže aktualizácia aj návrat sú
//! otázkou toho, čo sa s ním stane pri štarte. Tento modul beží **pred**
//! otvorením ledgeru a rozhoduje o troch veciach:
//!
//! * **Snímok pred migráciou.** Keď nový binár nájde databázu so staršou
//!   schémou, najprv ju celú skopíruje (`VACUUM INTO`) a overí, že sa kópia dá
//!   otvoriť. Až potom ju migruje. Keď sa snímok nepodarí, štart sa zastaví:
//!   migrácia bez cesty späť je presne to, čomu sa má aktualizácia vyhnúť.
//! * **Návrat na staršiu verziu.** Starší binár novšiu databázu neotvorí, pokiaľ
//!   novší binár výslovne nepovedal, že to smie (`downgrade_floor`). Ak smie,
//!   prenesie do čistej databázy svojej schémy všetko, čo pozná, a novšiu
//!   databázu nechá celú ako dôkaz. Stav aj identita domácnosti tak návrat
//!   prežijú bez zálohy a bez nového párovania.
//! * **Obnova zo zálohy.** Iba keď súčasná databáza chýba, je poškodená alebo
//!   ju tento binár nesmie prevziať. Zdravú databázu obnova nikdy neprepíše.
//!   Po obnove sa nevie, čo sa medzitým odobralo, preto sa všetky spárované
//!   prístupy zrušia a párovanie sa robí znova; vlastník má stále `write_token`
//!   z nastavení app.
//!
//! Každý z týchto krokov končí riadkom v `core_releases`, takže sa dá dohľadať,
//! ktorá verzia kedy bežala a čo sa pri štarte stalo s databázou.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::ledger::{Ledger, LedgerError, SCHEMA_VERSION};

/// Najstaršia schéma, ktorej binár smie túto databázu prevziať pri návrate.
///
/// Zapisuje sa do každej databázy, ktorú tento binár otvorí. Starší binár ju
/// prečíta a databázu prevezme iba vtedy, keď je jeho schéma aspoň taká. Je to
/// rozhodnutie autora **novšej** verzie, lebo iba on vie, či starší kód môže
/// jej údaje bezpečne ignorovať.
///
/// Pravidlo pri novej verzii schémy: keď nové tabuľky a stĺpce iba pridávajú
/// funkcie a starší kód ich môže pokojne nevidieť, hranica ostáva. Keď nesú
/// obmedzenie, ktoré by starší kód obišiel (napríklad nová podmienka pravidla
/// alebo citlivé zariadenie), hranica sa zvýši na novú verziu. Predvolene je
/// rovná `SCHEMA_VERSION`, takže zabudnúť znamená zakázať návrat, nie povoliť
/// nebezpečný.
///
/// Schéma 14 (ELYSIUM-497) pridáva iba vzorky spotreby. Binár so schémou 13
/// ich pri návrate zahodí a nič, čo stráži prístup, tým nestratí, preto
/// hranica ostáva na 13.
pub const DOWNGRADE_FLOOR: i64 = 13;
const _: () = assert!(DOWNGRADE_FLOOR <= SCHEMA_VERSION);

/// Koľko snímok pred migráciou sa nechá. Zálohy vlastníka sa nemažú nikdy.
const KEEP_PRE_UPDATE: usize = 5;

/// Koľko záznamov vráti prehľad vydaní.
const RELEASE_LIMIT: i64 = 50;

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS schema_meta (
       key TEXT PRIMARY KEY,
       value TEXT NOT NULL
     );
     CREATE TABLE IF NOT EXISTS core_releases (
       sequence INTEGER PRIMARY KEY AUTOINCREMENT,
       at TEXT NOT NULL,
       event TEXT NOT NULL,
       app_version TEXT NOT NULL,
       previous_app_version TEXT,
       schema_from INTEGER NOT NULL,
       schema_to INTEGER NOT NULL,
       artifact TEXT,
       detail_json TEXT NOT NULL
     );";

/// Zapíše hranicu návratu. Volá sa pri každom otvorení ledgeru.
pub(crate) fn write_meta(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO schema_meta (key, value) VALUES ('downgrade_floor', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [DOWNGRADE_FLOOR.to_string()],
    )?;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum UpgradeError {
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("ledger error: {0}")]
    Ledger(#[from] LedgerError),
    #[error("file error: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "could not snapshot the database before migrating schema {from} to {to}, so it is left untouched: {reason}"
    )]
    SnapshotFailed { from: i64, to: i64, reason: String },
    #[error(
        "the database was written by a newer Genesis (schema {found}, this build knows {known}) that does not allow this build to take it over; restore a backup with GENESIS_RESTORE_BACKUP"
    )]
    TooNew { found: i64, known: i64 },
    #[error(
        "the database is unusable ({0}); it is left untouched, restore a backup with GENESIS_RESTORE_BACKUP"
    )]
    Unusable(String),
    #[error("taking over the newer database failed, it is left untouched: {0}")]
    DowngradeFailed(String),
    #[error("GENESIS_RESTORE_BACKUP must be the file name of a backup, not a path")]
    RestoreName,
    #[error("GENESIS_RESTORE_BACKUP names a backup that is not in the backup directory")]
    RestoreMissing,
    #[error("the backup cannot be restored: {0}")]
    RestoreInvalid(String),
    #[error("the backup belongs to another household and is not restored")]
    RestoreForeignHousehold,
}

/// Čo pri štarte leží na mieste databázy.
#[derive(Clone, Debug, PartialEq)]
pub enum Found {
    /// Súbor nie je alebo je prázdny: prvý štart.
    Missing,
    /// Súbor je, ale nedá sa otvoriť alebo neprešiel kontrolou integrity.
    Unreadable(String),
    Database {
        schema: i64,
        floor: Option<i64>,
        has_tables: bool,
    },
}

impl Found {
    /// Či ju tento binár môže použiť priamo alebo cez návrat.
    fn usable(&self) -> bool {
        match self {
            Found::Missing | Found::Unreadable(_) => false,
            Found::Database { schema, floor, .. } => {
                *schema <= SCHEMA_VERSION || floor.is_some_and(|floor| floor <= SCHEMA_VERSION)
            }
        }
    }
}

/// Prečíta databázu bez toho, aby ju menil.
///
/// Spojenie je na zápis, ale bez vytvorenia: horúci žurnál po výpadku musí
/// SQLite vrátiť späť, inak by sa čítal nedokončený zápis.
pub fn inspect(path: &Path) -> Found {
    match fs::metadata(path) {
        Ok(meta) if meta.len() > 0 => {}
        Ok(_) => return Found::Missing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Found::Missing,
        Err(error) => return Found::Unreadable(error.to_string()),
    }
    let connection = match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE) {
        Ok(connection) => connection,
        Err(error) => return Found::Unreadable(error.to_string()),
    };
    match describe(&connection) {
        Ok(found) => found,
        Err(error) => Found::Unreadable(error.to_string()),
    }
}

fn describe(connection: &Connection) -> rusqlite::Result<Found> {
    let check: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if check != "ok" {
        return Ok(Found::Unreadable(format!("integrity check: {check}")));
    }
    let schema: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let has_tables = connection
        .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")?
        .exists([])?;
    let floor = if table_exists(connection, "main", "schema_meta")? {
        connection
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'downgrade_floor'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|value| value.parse().ok())
    } else {
        None
    };
    Ok(Found::Database {
        schema,
        floor,
        has_tables,
    })
}

fn table_exists(connection: &Connection, schema: &str, table: &str) -> rusqlite::Result<bool> {
    connection
        .prepare(&format!(
            "SELECT 1 FROM {schema}.sqlite_master WHERE type = 'table' AND name = ?1"
        ))?
        .exists([table])
}

/// Čo štart potrebuje vedieť.
pub struct Options<'a> {
    pub ledger_path: &'a Path,
    pub backup_dir: Option<&'a Path>,
    pub restore_backup: Option<&'a str>,
    pub household_id: &'a str,
    pub now: DateTime<Utc>,
}

/// Čo sa s databázou stalo pred jej otvorením.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Prepared {
    /// Schéma, ktorú databáza mala, keď ju štart našiel.
    pub schema_found: i64,
    /// Snímok pred migráciou, meno súboru v priečinku záloh.
    pub snapshot: Option<String>,
    /// Návrat z novšej schémy a meno súboru, v ktorom novšia databáza ostala.
    pub downgrade: Option<Downgrade>,
    pub restore: Option<Restore>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Downgrade {
    pub from: i64,
    pub evidence: String,
    pub previous_app_version: Option<String>,
    pub tables: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Restore {
    Restored {
        backup: String,
        sha256: String,
        backup_schema: i64,
        replaced: String,
        evidence: Option<String>,
    },
    /// Súčasná databáza je použiteľná, takže sa neprepisuje.
    Skipped { backup: String },
}

/// Priečinok pre snímky a dôkazy. Bez `GENESIS_BACKUP_DIR` vedľa databázy.
pub fn artifact_dir(ledger_path: &Path, backup_dir: Option<&Path>) -> PathBuf {
    match backup_dir {
        Some(directory) => directory.to_path_buf(),
        None => ledger_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join("genesis-backups"),
    }
}

/// Pripraví databázu na otvorenie. Volá sa pred `Ledger::open`.
pub fn prepare(options: &Options<'_>) -> Result<Prepared, UpgradeError> {
    let path = options.ledger_path;
    let directory = artifact_dir(path, options.backup_dir);
    let mut prepared = Prepared::default();
    let mut found = inspect(path);

    if let Some(name) = options.restore_backup {
        if found.usable() {
            prepared.restore = Some(Restore::Skipped {
                backup: name.to_owned(),
            });
        } else {
            let replaced = match &found {
                Found::Missing => "missing".to_owned(),
                Found::Unreadable(reason) => format!("unreadable: {reason}"),
                Found::Database { schema, .. } => format!("schema {schema} not allowed here"),
            };
            prepared.restore = Some(restore(
                name,
                replaced,
                path,
                &directory,
                options.household_id,
                options.now,
            )?);
            found = inspect(path);
        }
    }

    match found {
        Found::Missing => {}
        Found::Unreadable(reason) => return Err(UpgradeError::Unusable(reason)),
        Found::Database { schema, floor, .. } if schema > SCHEMA_VERSION => {
            if !floor.is_some_and(|floor| floor <= SCHEMA_VERSION) {
                return Err(UpgradeError::TooNew {
                    found: schema,
                    known: SCHEMA_VERSION,
                });
            }
            prepared.schema_found = schema;
            prepared.downgrade = Some(downgrade(path, schema, &directory, options.now)?);
        }
        Found::Database {
            schema, has_tables, ..
        } => {
            prepared.schema_found = schema;
            if has_tables && schema < SCHEMA_VERSION {
                prepared.snapshot = Some(snapshot(path, schema, &directory, options.now)?);
            }
        }
    }
    Ok(prepared)
}

fn moment(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Millis, true)
        .replace(':', "-")
}

/// Kópia databázy pred migráciou. Nepodarená kópia zastaví štart.
fn snapshot(
    path: &Path,
    schema: i64,
    directory: &Path,
    now: DateTime<Utc>,
) -> Result<String, UpgradeError> {
    let failed = |reason: String| UpgradeError::SnapshotFailed {
        from: schema,
        to: SCHEMA_VERSION,
        reason,
    };
    fs::create_dir_all(directory).map_err(|error| failed(error.to_string()))?;
    let name = format!(
        "{}pre-update-v{schema}-{}{}",
        crate::backup::PREFIX,
        moment(now),
        crate::backup::SUFFIX
    );
    let target = directory.join(&name);
    if target.exists() {
        return Err(failed(format!("{name} already exists")));
    }
    let written = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .and_then(|connection| {
            connection.execute("VACUUM INTO ?1", [target.to_string_lossy().as_ref()])
        })
        .map_err(|error| error.to_string())
        .and_then(|_| match inspect(&target) {
            Found::Database { schema: copied, .. } if copied == schema => Ok(()),
            other => Err(format!("the copy does not read back: {other:?}")),
        });
    if let Err(reason) = written {
        let _ = fs::remove_file(&target);
        return Err(failed(reason));
    }
    prune_pre_update(directory);
    Ok(name)
}

/// Nechá posledných pár snímok pred migráciou. Ostatné zálohy sa nedotkne.
fn prune_pre_update(directory: &Path) {
    let Ok(listed) = crate::backup::list(directory) else {
        return;
    };
    for old in listed
        .iter()
        .filter(|backup| backup.kind == crate::backup::Kind::PreUpdate)
        .skip(KEEP_PRE_UPDATE)
    {
        if let Err(error) = fs::remove_file(&old.path) {
            tracing::warn!(%error, path = %old.path, "an old pre-update snapshot was not removed");
        }
    }
}

/// Presunie databázu a jej pomocné súbory do priečinka záloh ako dôkaz.
fn set_aside(path: &Path, target: &Path) -> std::io::Result<()> {
    move_file(path, target)?;
    for suffix in ["-journal", "-wal", "-shm"] {
        let sibling = sibling(path, suffix);
        if sibling.exists() {
            move_file(&sibling, &self::sibling(target, suffix))?;
        }
    }
    Ok(())
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    // Iný súborový systém: kópia a až potom zmazanie, aby dôkaz nezmizol.
    fs::copy(from, to)?;
    fs::remove_file(from)
}

/// Prevezme novšiu databázu do schémy tohto binára.
///
/// Nová databáza vznikne vedľa, so schémou tohto binára, a dostane z novšej
/// všetky riadky tabuliek, ktoré tento binár pozná, v stĺpcoch, ktoré pozná.
/// Migrácie iba pridávajú, takže každý stĺpec staršej schémy v novšej je.
/// Keby nebol alebo by riadky porušili cudzí kľúč, návrat sa zastaví a novšia
/// databáza ostane, kde bola.
fn downgrade(
    path: &Path,
    from: i64,
    directory: &Path,
    now: DateTime<Utc>,
) -> Result<Downgrade, UpgradeError> {
    let temporary = sibling(path, ".downgrade");
    let _ = fs::remove_file(&temporary);
    let built = project(path, &temporary);
    let (tables, previous_app_version) = match built {
        Ok(result) => result,
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            return Err(UpgradeError::DowngradeFailed(error.to_string()));
        }
    };
    fs::create_dir_all(directory)?;
    let evidence = format!(
        "{}before-downgrade-v{from}-{}{}",
        crate::backup::PREFIX,
        moment(now),
        crate::backup::SUFFIX
    );
    if let Err(error) = set_aside(path, &directory.join(&evidence)) {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    fs::rename(&temporary, path)?;
    Ok(Downgrade {
        from,
        evidence,
        previous_app_version,
        tables,
    })
}

fn project(newer: &Path, target: &Path) -> Result<(usize, Option<String>), UpgradeError> {
    drop(Ledger::open(target)?);
    let mut connection = Connection::open(target)?;
    connection.execute_batch("PRAGMA foreign_keys = OFF")?;
    connection.execute(
        "ATTACH DATABASE ?1 AS newer",
        [newer.to_string_lossy().as_ref()],
    )?;
    let previous_app_version = if table_exists(&connection, "newer", "schema_meta")? {
        connection
            .query_row(
                "SELECT value FROM newer.schema_meta WHERE key = 'app_version'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
    } else {
        None
    };
    let tables: Vec<String> = connection
        .prepare(
            "SELECT name FROM main.sqlite_master WHERE type = 'table'
               AND name NOT LIKE 'sqlite_%' AND name <> 'schema_meta' ORDER BY name",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let transaction = connection.transaction()?;
    let mut copied = 0;
    for table in &tables {
        if !table_exists(&transaction, "newer", table)? {
            continue;
        }
        let ours = columns(&transaction, "main", table)?;
        let theirs = columns(&transaction, "newer", table)?;
        if let Some(missing) = ours.iter().find(|column| !theirs.contains(column)) {
            return Err(UpgradeError::DowngradeFailed(format!(
                "{table}.{missing} is not in the newer database"
            )));
        }
        let list = ours
            .iter()
            .map(|column| quote(column))
            .collect::<Vec<_>>()
            .join(", ");
        let table = quote(table);
        transaction.execute_batch(&format!(
            "DELETE FROM main.{table};
             INSERT INTO main.{table} ({list}) SELECT {list} FROM newer.{table};"
        ))?;
        copied += 1;
    }
    let violations = transaction
        .prepare("PRAGMA main.foreign_key_check")?
        .query_map([], |_| Ok(()))?
        .count();
    if violations > 0 {
        return Err(UpgradeError::DowngradeFailed(format!(
            "{violations} rows would break a foreign key"
        )));
    }
    transaction.commit()?;
    connection.execute_batch("DETACH DATABASE newer")?;
    Ok((copied, previous_app_version))
}

fn columns(connection: &Connection, schema: &str, table: &str) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare(&format!("SELECT name FROM {schema}.pragma_table_info(?1)"))?
        .query_map([table], |row| row.get(0))?
        .collect()
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Nahradí nepoužiteľnú databázu zálohou z priečinka záloh.
fn restore(
    name: &str,
    replaced: String,
    path: &Path,
    directory: &Path,
    household_id: &str,
    now: DateTime<Utc>,
) -> Result<Restore, UpgradeError> {
    if name.is_empty()
        || name.contains(['/', '\\'])
        || name.starts_with('.')
        || !name.ends_with(crate::backup::SUFFIX)
    {
        return Err(UpgradeError::RestoreName);
    }
    let source = directory.join(name);
    if !source.is_file() {
        return Err(UpgradeError::RestoreMissing);
    }
    let backup_schema = validate_backup(&source, household_id)?;
    let sha256 = file_sha256(&source)?;

    let evidence = if path.exists() {
        let evidence = format!(
            "{}replaced-{}{}",
            crate::backup::PREFIX,
            moment(now),
            crate::backup::SUFFIX
        );
        set_aside(path, &directory.join(&evidence))?;
        Some(evidence)
    } else {
        None
    };
    let staged = sibling(path, ".restore");
    let _ = fs::remove_file(&staged);
    fs::copy(&source, &staged)?;
    fs::File::open(&staged)?.sync_all()?;
    fs::rename(&staged, path)?;
    Ok(Restore::Restored {
        backup: name.to_owned(),
        sha256,
        backup_schema,
        replaced,
        evidence,
    })
}

/// Záloha sa obnoví iba celá, z tejto domácnosti a s čitateľnou schémou.
fn validate_backup(source: &Path, household_id: &str) -> Result<i64, UpgradeError> {
    let invalid = |reason: &str| UpgradeError::RestoreInvalid(reason.to_owned());
    let (schema, floor) = match inspect(source) {
        Found::Database {
            schema,
            floor,
            has_tables: true,
        } => (schema, floor),
        Found::Database { .. } | Found::Missing => return Err(invalid("the file is empty")),
        Found::Unreadable(reason) => return Err(UpgradeError::RestoreInvalid(reason)),
    };
    if schema > SCHEMA_VERSION && !floor.is_some_and(|floor| floor <= SCHEMA_VERSION) {
        return Err(invalid(
            "it was written by a newer Genesis this build may not take over",
        ));
    }
    let connection = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    if !table_exists(&connection, "main", "commands")? {
        return Err(invalid("it is not a Genesis database"));
    }
    let tables: Vec<String> = connection
        .prepare(
            "SELECT m.name FROM sqlite_master m
             WHERE m.type = 'table' AND EXISTS (
               SELECT 1 FROM pragma_table_info(m.name) WHERE name = 'household_id')",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for table in tables {
        let foreign = connection
            .prepare(&format!(
                "SELECT 1 FROM {} WHERE household_id <> ?1 LIMIT 1",
                quote(&table)
            ))?
            .exists([household_id])?;
        if foreign {
            return Err(UpgradeError::RestoreForeignHousehold);
        }
    }
    Ok(schema)
}

fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Jeden riadok auditu vydaní.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ReleaseEvent {
    pub sequence: i64,
    pub at: String,
    pub event: String,
    pub app_version: String,
    pub previous_app_version: Option<String>,
    pub schema_from: i64,
    pub schema_to: i64,
    pub artifact: Option<String>,
    pub detail: Value,
}

/// Prehľad pre vlastníka: čo beží a čo sa s databázou dialo.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Releases {
    pub app_version: String,
    pub schema_version: i64,
    pub downgrade_floor: i64,
    pub events: Vec<ReleaseEvent>,
}

fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    let parse = |raw: &str| -> Vec<u64> {
        raw.split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect()
    };
    parse(left).cmp(&parse(right))
}

/// Zapíše, čo sa pri štarte stalo, a dokončí obnovu.
///
/// Volá sa hneď po `Ledger::open` a pred prevzatím grantov a povelov. Opakovaný
/// štart tej istej verzie nepíše nič; audit má hovoriť o zmenách, nie o
/// reštartoch.
pub fn record_start(
    ledger: &mut Ledger,
    prepared: &Prepared,
    app_version: &str,
    now: DateTime<Utc>,
) -> Result<Vec<ReleaseEvent>, LedgerError> {
    let at = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let transaction = ledger.connection_mut().transaction()?;
    let stored_version: Option<String> = transaction
        .query_row(
            "SELECT value FROM schema_meta WHERE key = 'app_version'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let previous = prepared
        .downgrade
        .as_ref()
        .and_then(|downgrade| downgrade.previous_app_version.clone())
        .or(stored_version);
    let mut pending: Vec<(&str, Option<String>, Value)> = Vec::new();

    match &prepared.restore {
        Some(Restore::Restored {
            backup,
            sha256,
            backup_schema,
            replaced,
            evidence,
        }) => {
            // Po obnove sa nevie, čo sa po zálohe odobralo. Odobraný prístup sa
            // nesmie vrátiť, preto sa ruší všetko spárované a páruje sa znova.
            let revoked_by = "genesis-restore";
            let credentials = transaction.execute(
                "UPDATE credentials SET revoked_at = ?1, revoked_by = ?2 WHERE revoked_at IS NULL",
                params![at, revoked_by],
            )?;
            let support = transaction.execute(
                "UPDATE support_access SET revoked_at = ?1 WHERE revoked_at IS NULL",
                [&at],
            )?;
            let guest = transaction.execute(
                "UPDATE guest_grants SET revoked_at = ?1 WHERE revoked_at IS NULL",
                [&at],
            )?;
            pending.push((
                "restored",
                Some(backup.clone()),
                json!({
                    "sha256": sha256,
                    "backup_schema": backup_schema,
                    "replaced": replaced,
                    "evidence": evidence,
                    "revoked_credentials": credentials,
                    "revoked_support_access": support,
                    "revoked_guest_grants": guest,
                    "note": "access opened after the backup is unknown; check sensitive devices and pair again",
                }),
            ));
        }
        Some(Restore::Skipped { backup }) => {
            // Raz od poslednej skutočnej obnovy stačí; každý reštart by inak
            // pridal ten istý riadok.
            let already = transaction
                .prepare(
                    "SELECT 1 FROM core_releases
                     WHERE event = 'restore_skipped' AND artifact = ?1
                       AND sequence > COALESCE(
                         (SELECT max(sequence) FROM core_releases WHERE event = 'restored'), 0)",
                )?
                .exists([backup])?;
            if !already {
                pending.push((
                    "restore_skipped",
                    Some(backup.clone()),
                    json!({ "reason": "the current database is usable and is never overwritten; clear the restore option" }),
                ));
            }
        }
        None => {}
    }
    if let Some(downgrade) = &prepared.downgrade {
        pending.push((
            "downgraded",
            Some(downgrade.evidence.clone()),
            json!({ "from_schema": downgrade.from, "tables": downgrade.tables }),
        ));
    }
    let version_event = match previous.as_deref() {
        None if prepared.schema_found == 0
            && prepared.snapshot.is_none()
            && prepared.downgrade.is_none()
            && !matches!(prepared.restore, Some(Restore::Restored { .. })) =>
        {
            Some("installed")
        }
        None => Some("first_recorded"),
        Some(previous) if previous == app_version => None,
        Some(previous) if compare_versions(app_version, previous).is_lt() => Some("rolled_back"),
        Some(_) => Some("updated"),
    };
    if let Some(event) = version_event {
        pending.push((
            event,
            prepared.snapshot.clone(),
            json!({ "pre_update_snapshot": prepared.snapshot }),
        ));
    } else if let Some(snapshot) = &prepared.snapshot {
        pending.push((
            "migrated",
            Some(snapshot.clone()),
            json!({ "pre_update_snapshot": snapshot }),
        ));
    }

    let mut written = Vec::new();
    for (event, artifact, detail) in pending {
        transaction.execute(
            "INSERT INTO core_releases
             (at, event, app_version, previous_app_version, schema_from, schema_to, artifact,
              detail_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                at,
                event,
                app_version,
                previous,
                prepared.schema_found,
                SCHEMA_VERSION,
                artifact,
                detail.to_string()
            ],
        )?;
        written.push(ReleaseEvent {
            sequence: transaction.last_insert_rowid(),
            at: at.clone(),
            event: event.to_owned(),
            app_version: app_version.to_owned(),
            previous_app_version: previous.clone(),
            schema_from: prepared.schema_found,
            schema_to: SCHEMA_VERSION,
            artifact,
            detail,
        });
    }
    transaction.execute(
        "INSERT INTO schema_meta (key, value) VALUES ('app_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [app_version],
    )?;
    transaction.commit()?;
    Ok(written)
}

/// Posledné záznamy auditu vydaní, najnovší prvý.
pub fn releases(ledger: &Ledger, app_version: &str) -> Result<Releases, LedgerError> {
    let mut statement = ledger.connection().prepare(
        "SELECT sequence, at, event, app_version, previous_app_version, schema_from, schema_to,
                artifact, detail_json
         FROM core_releases ORDER BY sequence DESC LIMIT ?1",
    )?;
    let events = statement
        .query_map([RELEASE_LIMIT], |row| {
            let detail: String = row.get(8)?;
            Ok(ReleaseEvent {
                sequence: row.get(0)?,
                at: row.get(1)?,
                event: row.get(2)?,
                app_version: row.get(3)?,
                previous_app_version: row.get(4)?,
                schema_from: row.get(5)?,
                schema_to: row.get(6)?,
                artifact: row.get(7)?,
                detail: serde_json::from_str(&detail).unwrap_or(Value::Null),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Releases {
        app_version: app_version.to_owned(),
        schema_version: SCHEMA_VERSION,
        downgrade_floor: DOWNGRADE_FLOOR,
        events,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        identity::{self, Role},
        ledger::{Actor, ActorType, CommandRequest},
    };
    use serde_json::Value;

    const HOME: &str = "pilot-home";

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("genesis-upgrade-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn command(ledger: &mut Ledger, household: &str, id: &str) {
        ledger
            .accept(CommandRequest {
                household_id: household.to_owned(),
                command_id: id.to_owned(),
                device_id: "ha:light.living".to_owned(),
                capability_id: "power".to_owned(),
                value: Value::Bool(true),
                actor: Actor {
                    actor_type: ActorType::User,
                    actor_id: "pilot-owner".to_owned(),
                },
                idempotency_key: format!("idem-{id}"),
                correlation_id: format!("corr-{id}"),
            })
            .unwrap();
    }

    fn paired(ledger: &mut Ledger, now: DateTime<Utc>) -> String {
        let pairing =
            identity::start_pairing(ledger, HOME, Role::Member, "member-1", "owner", now).unwrap();
        identity::redeem(ledger, HOME, &pairing.code, now)
            .unwrap()
            .unwrap()
            .credential_id
    }

    /// Databáza, ako ju zanechala schéma 12: bez auditu vydaní a hranice.
    fn schema_12(path: &Path) {
        let mut ledger = Ledger::open(path).unwrap();
        command(&mut ledger, HOME, "cmd:old");
        ledger
            .connection()
            .execute_batch(
                "DROP TABLE core_releases; DROP TABLE schema_meta; PRAGMA user_version = 12;",
            )
            .unwrap();
    }

    fn options<'a>(
        path: &'a Path,
        backups: &'a Path,
        restore: Option<&'a str>,
        now: &str,
    ) -> Options<'a> {
        Options {
            ledger_path: path,
            backup_dir: Some(backups),
            restore_backup: restore,
            household_id: HOME,
            now: at(now),
        }
    }

    fn start(prepared: &Prepared, path: &Path, version: &str, now: &str) -> Vec<ReleaseEvent> {
        let mut ledger = Ledger::open(path).unwrap();
        record_start(&mut ledger, prepared, version, at(now)).unwrap()
    }

    fn schema_of(path: &Path) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap()
    }

    fn count(path: &Path, sql: &str) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn a_first_start_is_installed_and_a_restart_of_the_same_version_writes_nothing() {
        let directory = scratch("install");
        let path = directory.join("ledger.sqlite3");
        let backups = directory.join("backups");

        let prepared = prepare(&options(&path, &backups, None, "2026-12-07T10:00:00Z")).unwrap();
        assert_eq!(prepared, Prepared::default());
        let events = start(&prepared, &path, "0.1.9", "2026-12-07T10:00:00Z");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "installed");
        assert_eq!(events[0].schema_to, SCHEMA_VERSION);

        let again = prepare(&options(&path, &backups, None, "2026-12-07T10:05:00Z")).unwrap();
        assert!(
            again.snapshot.is_none(),
            "a current schema needs no snapshot"
        );
        assert!(start(&again, &path, "0.1.9", "2026-12-07T10:05:00Z").is_empty());

        let ledger = Ledger::open(&path).unwrap();
        let listed = releases(&ledger, "0.1.9").unwrap();
        assert_eq!(listed.events.len(), 1);
        assert_eq!(listed.downgrade_floor, DOWNGRADE_FLOOR);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn an_older_schema_is_snapshotted_and_the_snapshot_reads_back_before_migration() {
        let directory = scratch("snapshot");
        let path = directory.join("ledger.sqlite3");
        let backups = directory.join("backups");
        schema_12(&path);

        let prepared = prepare(&options(&path, &backups, None, "2026-12-07T10:00:00Z")).unwrap();
        let name = prepared
            .snapshot
            .clone()
            .expect("no snapshot before migration");
        assert_eq!(prepared.schema_found, 12);
        assert!(name.starts_with("genesis-ledger-pre-update-v12-"), "{name}");
        let copy = backups.join(&name);
        // Snímok je databáza schémy 12 s pôvodným obsahom, nie už migrovaná.
        assert_eq!(schema_of(&copy), 12);
        assert_eq!(count(&copy, "SELECT count(*) FROM commands"), 1);
        assert_eq!(schema_of(&path), 12, "prepare must not migrate");

        let events = start(&prepared, &path, "0.1.9", "2026-12-07T10:00:00Z");
        assert_eq!(events[0].event, "first_recorded");
        assert_eq!(events[0].schema_from, 12);
        assert_eq!(events[0].artifact.as_deref(), Some(name.as_str()));
        assert_eq!(schema_of(&path), SCHEMA_VERSION);

        // Snímok je v zozname záloh so svojím druhom a schémou.
        let listed = crate::backup::list(&backups).unwrap();
        assert_eq!(listed[0].kind, crate::backup::Kind::PreUpdate);
        assert_eq!(listed[0].schema_version, Some(12));
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_failed_snapshot_refuses_the_start_and_leaves_the_database_untouched() {
        let directory = scratch("snapshot-fails");
        let path = directory.join("ledger.sqlite3");
        schema_12(&path);
        // Priečinok záloh je súbor, takže snímok vzniknúť nemôže.
        let blocked = directory.join("backups");
        fs::write(&blocked, b"not a directory").unwrap();

        let error = prepare(&options(&path, &blocked, None, "2026-12-07T10:00:00Z")).unwrap_err();
        assert!(
            matches!(error, UpgradeError::SnapshotFailed { from: 12, .. }),
            "{error}"
        );
        assert_eq!(schema_of(&path), 12);
        assert_eq!(count(&path, "SELECT count(*) FROM commands"), 1);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn only_the_newest_pre_update_snapshots_are_kept() {
        let directory = scratch("prune");
        let path = directory.join("ledger.sqlite3");
        let backups = directory.join("backups");
        fs::create_dir_all(&backups).unwrap();
        let manual = backups.join("genesis-ledger-2026-01-01T00-00-00.000Z.sqlite3");
        fs::write(&manual, b"owner backup").unwrap();
        for hour in 0..7 {
            schema_12(&path);
            let now = format!("2026-12-07T{hour:02}:00:00Z");
            prepare(&options(&path, &backups, None, &now)).unwrap();
            fs::remove_file(&path).unwrap();
        }
        let listed = crate::backup::list(&backups).unwrap();
        let snapshots = listed
            .iter()
            .filter(|backup| backup.kind == crate::backup::Kind::PreUpdate)
            .count();
        assert_eq!(snapshots, KEEP_PRE_UPDATE);
        assert!(manual.exists(), "an owner backup must never be pruned");
        fs::remove_dir_all(&directory).unwrap();
    }

    /// Databáza novšej verzie: navyše stĺpec, tabuľka a hranica návratu.
    fn newer(path: &Path, floor: Option<i64>) -> String {
        let mut ledger = Ledger::open(path).unwrap();
        command(&mut ledger, HOME, "cmd:newer");
        let credential = paired(&mut ledger, at("2026-12-07T09:00:00Z"));
        let floor = floor
            .map(|floor| {
                format!("UPDATE schema_meta SET value = '{floor}' WHERE key = 'downgrade_floor';")
            })
            .unwrap_or_else(|| "DELETE FROM schema_meta;".to_owned());
        ledger
            .connection()
            .execute_batch(&format!(
                "ALTER TABLE commands ADD COLUMN future_note TEXT;
                 CREATE TABLE future_feature (id TEXT PRIMARY KEY);
                 INSERT INTO future_feature VALUES ('x');
                 INSERT INTO schema_meta (key, value) VALUES ('app_version', '0.2.0')
                   ON CONFLICT(key) DO UPDATE SET value = excluded.value;
                 {floor}
                 PRAGMA user_version = {};",
                SCHEMA_VERSION + 1
            ))
            .unwrap();
        credential
    }

    #[test]
    fn a_newer_database_that_allows_it_is_taken_over_and_kept_whole_as_evidence() {
        let directory = scratch("downgrade");
        let path = directory.join("ledger.sqlite3");
        let backups = directory.join("backups");
        let credential = newer(&path, Some(SCHEMA_VERSION));

        let prepared = prepare(&options(&path, &backups, None, "2026-12-07T10:00:00Z")).unwrap();
        let downgrade = prepared.downgrade.clone().expect("no downgrade");
        assert_eq!(downgrade.from, SCHEMA_VERSION + 1);
        assert_eq!(downgrade.previous_app_version.as_deref(), Some("0.2.0"));

        // Novšia databáza ostala celá, so svojou schémou a stĺpcom navyše.
        let evidence = backups.join(&downgrade.evidence);
        assert_eq!(schema_of(&evidence), SCHEMA_VERSION + 1);
        assert_eq!(count(&evidence, "SELECT count(*) FROM future_feature"), 1);

        // Prevzatá má schému tohto binára, povely aj identitu, a nič navyše.
        assert_eq!(schema_of(&path), SCHEMA_VERSION);
        assert_eq!(
            count(
                &path,
                "SELECT count(*) FROM commands WHERE command_id = 'cmd:newer'"
            ),
            1
        );
        assert_eq!(
            count(
                &path,
                "SELECT count(*) FROM sqlite_master WHERE name = 'future_feature'"
            ),
            0
        );
        let events = start(&prepared, &path, "0.1.9", "2026-12-07T10:00:00Z");
        let names: Vec<_> = events.iter().map(|event| event.event.as_str()).collect();
        assert_eq!(names, ["downgraded", "rolled_back"]);
        assert_eq!(events[1].previous_app_version.as_deref(), Some("0.2.0"));

        let ledger = Ledger::open(&path).unwrap();
        let views = identity::credentials(&ledger, HOME).unwrap();
        assert!(
            views
                .iter()
                .any(|view| view.credential_id == credential && view.revoked_at.is_none()),
            "the member must not have to pair again after a rollback"
        );
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_newer_database_without_permission_is_refused_and_left_alone() {
        for floor in [None, Some(SCHEMA_VERSION + 1)] {
            let directory = scratch("too-new");
            let path = directory.join("ledger.sqlite3");
            let backups = directory.join("backups");
            newer(&path, floor);

            let error =
                prepare(&options(&path, &backups, None, "2026-12-07T10:00:00Z")).unwrap_err();
            assert!(matches!(error, UpgradeError::TooNew { .. }), "{error}");
            assert_eq!(schema_of(&path), SCHEMA_VERSION + 1);
            assert!(
                !backups.exists(),
                "nothing may be written next to a refused database"
            );
            fs::remove_dir_all(&directory).unwrap();
        }
    }

    fn corrupt(path: &Path) {
        fs::write(path, vec![0x5a; 8192]).unwrap();
    }

    #[test]
    fn a_healthy_database_is_never_overwritten_by_a_restore() {
        let directory = scratch("restore-skipped");
        let path = directory.join("ledger.sqlite3");
        let backups = directory.join("backups");
        let mut ledger = Ledger::open(&path).unwrap();
        command(&mut ledger, HOME, "cmd:1");
        let backup = crate::backup::write(&ledger, &backups, at("2026-12-07T08:00:00Z")).unwrap();
        command(&mut ledger, HOME, "cmd:2");
        drop(ledger);

        for minute in ["10:00", "10:05"] {
            let now = format!("2026-12-07T{minute}:00Z");
            let prepared = prepare(&options(&path, &backups, Some(&backup.name), &now)).unwrap();
            assert!(matches!(prepared.restore, Some(Restore::Skipped { .. })));
            start(&prepared, &path, "0.1.9", &now);
        }
        assert_eq!(count(&path, "SELECT count(*) FROM commands"), 2);
        // Pripomienka, že voľba ostala nastavená, je v audite raz, nie pri
        // každom reštarte.
        assert_eq!(
            count(
                &path,
                "SELECT count(*) FROM core_releases WHERE event = 'restore_skipped'"
            ),
            1
        );
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_corrupt_database_is_restored_and_every_paired_access_must_pair_again() {
        let directory = scratch("restore");
        let path = directory.join("ledger.sqlite3");
        let backups = directory.join("backups");
        let mut ledger = Ledger::open(&path).unwrap();
        command(&mut ledger, HOME, "cmd:1");
        let credential = paired(&mut ledger, at("2026-12-07T07:00:00Z"));
        crate::support_access::issue(&ledger, HOME, "owner", at("2026-12-07T07:30:00Z")).unwrap();
        let backup = crate::backup::write(&ledger, &backups, at("2026-12-07T08:00:00Z")).unwrap();
        drop(ledger);
        corrupt(&path);

        // Bez obnovy sa s poškodenou databázou nenaštartuje.
        let error = prepare(&options(&path, &backups, None, "2026-12-07T10:00:00Z")).unwrap_err();
        assert!(matches!(error, UpgradeError::Unusable(_)), "{error}");

        let prepared = prepare(&options(
            &path,
            &backups,
            Some(&backup.name),
            "2026-12-07T10:00:00Z",
        ))
        .unwrap();
        let Some(Restore::Restored {
            evidence, sha256, ..
        }) = &prepared.restore
        else {
            panic!("not restored: {prepared:?}");
        };
        assert_eq!(sha256.len(), 64);
        // Poškodená databáza ostala ako dôkaz, bajt po bajte.
        let evidence = backups.join(evidence.as_deref().unwrap());
        assert_eq!(fs::read(&evidence).unwrap(), vec![0x5a; 8192]);

        let events = start(&prepared, &path, "0.1.9", "2026-12-07T10:00:00Z");
        assert_eq!(events[0].event, "restored");
        assert_eq!(events[0].detail["revoked_credentials"], 1);
        assert_eq!(events[0].detail["revoked_support_access"], 1);
        assert_eq!(count(&path, "SELECT count(*) FROM commands"), 1);

        let ledger = Ledger::open(&path).unwrap();
        let views = identity::credentials(&ledger, HOME).unwrap();
        let view = views
            .iter()
            .find(|view| view.credential_id == credential)
            .unwrap();
        assert!(
            view.revoked_at.is_some(),
            "a restored credential must not work"
        );
        assert_eq!(
            count(
                &path,
                "SELECT count(*) FROM support_access WHERE revoked_at IS NULL"
            ),
            0
        );
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_restore_refuses_paths_missing_files_and_other_households() {
        let directory = scratch("restore-refused");
        let path = directory.join("ledger.sqlite3");
        let backups = directory.join("backups");
        let mut other = Ledger::open(directory.join("other.sqlite3")).unwrap();
        command(&mut other, "other-home", "cmd:foreign");
        let foreign = crate::backup::write(&other, &backups, at("2026-12-07T08:00:00Z")).unwrap();
        drop(other);
        corrupt(&path);

        for (name, expected) in [
            ("../ledger.sqlite3", "name"),
            ("genesis-ledger-missing.sqlite3", "missing"),
            (foreign.name.as_str(), "household"),
        ] {
            let error = prepare(&options(
                &path,
                &backups,
                Some(name),
                "2026-12-07T10:00:00Z",
            ))
            .unwrap_err();
            let matched = match expected {
                "name" => matches!(error, UpgradeError::RestoreName),
                "missing" => matches!(error, UpgradeError::RestoreMissing),
                _ => matches!(error, UpgradeError::RestoreForeignHousehold),
            };
            assert!(matched, "{name}: {error}");
            // Odmietnutá obnova nič nepresunie: poškodený súbor je na mieste.
            assert_eq!(fs::read(&path).unwrap(), vec![0x5a; 8192]);
        }
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn versions_compare_by_number_not_by_text() {
        assert!(compare_versions("0.1.10", "0.1.9").is_gt());
        assert!(compare_versions("0.1.8", "0.1.9").is_lt());
        assert!(compare_versions("1.0.0", "0.9.9").is_gt());
    }
}
