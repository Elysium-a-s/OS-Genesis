# ELYSIUM-483: aktualizácia, návrat a obnova identity

Čo Genesis pri štarte robí s databázou, aby aktualizácia nemohla zničiť stav ani identitu domácnosti, a čo z požiadavky ešte nie je hotové. Prevádzkový postup zálohy je v [ELYSIUM-348](ELYSIUM-348-obnova.md), inštalácia HA app v [ELYSIUM-352](ELYSIUM-352-instalacia.md).

## Čo sa deje pri štarte

Core pred otvorením ledgeru prečíta, čo leží na mieste databázy (`upgrade::prepare` v `core/src/upgrade.rs`), a podľa toho urobí najviac jednu z týchto vecí:

| Čo našiel | Čo urobí | Keď sa to nedá bezpečne |
| --- | --- | --- |
| Staršiu schému | Snímok `genesis-ledger-pre-update-v<schéma>-<čas>.sqlite3` cez `VACUUM INTO`. Overí, že sa dá otvoriť a má pôvodnú schému. Až potom migruje. | Štart sa zastaví a databáza ostane v starej schéme. Migrácia bez cesty späť sa nespustí. |
| Novšiu schému, ktorá návrat dovoľuje | Prevezme ju do čistej databázy svojej schémy: všetky tabuľky a stĺpce, ktoré pozná. Novšiu databázu nechá celú ako `genesis-ledger-before-downgrade-v<schéma>-<čas>.sqlite3`. | Ak by chýbal stĺpec alebo prenos porušil cudzí kľúč, návrat sa zastaví a novšia databáza ostane nedotknutá. |
| Novšiu schému, ktorá návrat nedovoľuje | Nič. Štart sa zastaví s chybou, ktorá radí obnovu zálohy. | — |
| Poškodenú databázu (`quick_check`) | Nič. Štart sa zastaví a databáza ostane nedotknutá ako dôkaz. | — |

Snímky pred migráciou sa držia posledných päť. Zálohy vlastníka (`POST /v1/backup`) a odložené databázy sa nemažú nikdy. Všetko je v `GET /v1/backup` s druhom (`manual`, `pre_update`, `replaced`, `before_downgrade`) a menom, ktoré sa zadáva do obnovy.

## Kedy smie starší binár prevziať novšiu databázu

Každý binár zapisuje do databázy `downgrade_floor`: najstaršiu schému, ktorej binár ju smie prevziať. Rozhoduje autor **novšej** verzie, lebo iba on vie, či starší kód môže jeho údaje ignorovať:

- nové tabuľky a stĺpce iba pridávajú funkciu → hranica ostáva na staršej schéme a návrat funguje bez zálohy,
- nesú obmedzenie, ktoré by starší kód obišiel (napríklad podmienka pravidla alebo citlivé zariadenie) → hranica sa zvýši a starší binár databázu odmietne.

Predvolená hranica je rovná `SCHEMA_VERSION`. Kto ju pri novej schéme zabudne rozhodnúť, zakáže návrat, nepovolí nebezpečný. Prvá schéma s hranicou je 13, takže návrat na 0.1.8 a staršie stále ide iba cez zálohu.

Pri povolenom návrate prežije všetko, čo starší binár pozná: povely a ich audit, granty, kreditívy aj párovania. Členovia sa teda znova párovať nemusia.

## Obnova zo zálohy

Voľba `restore_backup` v HA app (`GENESIS_RESTORE_BACKUP`) je **meno súboru** v `/data/backups`, nie cesta. Záloha sa obnoví iba vtedy, keď databáza chýba, je poškodená alebo ju tento binár nesmie prevziať. **Zdravú databázu obnova nikdy neprepíše.** Keď je voľba nastavená a databáza je v poriadku, štart pokračuje a audit raz zapíše `restore_skipped`.

Záloha sa pred obnovou overí:
- celá prejde `quick_check`,
- jej schému tento binár pozná alebo ju smie prevziať,
- je to ledger Genesis,
- všetky riadky s `household_id` patria tejto domácnosti. Záloha inej domácnosti sa neobnoví (súvisí s ELYSIUM-500).

Nahradená databáza ostane bajt po bajte ako `genesis-ledger-replaced-<čas>.sqlite3`.

**Identita po obnove.** Po obnove sa nevie, čo sa po zálohe odobralo. Keby obnova vrátila odobraný token, stratený telefón by znova otvoril domácnosť. Preto sa zrušia všetky spárované kreditívy, servisné prístupy aj hosťovské oprávnenia. Členovia sa spárujú znova; vlastník má stále `write_token` z nastavení app. To je „bezpečné opätovné párovanie“ z akceptácie: nič odobrané sa nevráti, za cenu nového párovania.

**Fyzický stav po obnove.** Granty, ktoré záloha pozná, prevezme `grant::resume` ako po každom reštarte. Prístup otvorený **po** zálohe záloha nepozná. Audit to v zázname `restored` hovorí výslovne a citlivé zariadenia treba po obnove skontrolovať.

## Audit

`GET /v1/system/releases` (iba vlastník) vracia verziu app, schému, hranicu návratu a posledných 50 udalostí. Opakovaný štart tej istej verzie nepíše nič.

| Udalosť | Kedy |
| --- | --- |
| `installed` | prvý štart na prázdnej databáze |
| `first_recorded` | prvý štart s auditom na databáze, ktorá už existovala |
| `updated` / `rolled_back` | verzia app je vyššia / nižšia ako pri poslednom štarte |
| `migrated` | migrácia schémy bez zmeny verzie app |
| `downgraded` | prevzatie novšej databázy; `artifact` je odložená novšia databáza |
| `restored` | obnova zo zálohy; detail nesie SHA-256 zálohy, čo nahradila a koľko prístupov zrušila |
| `restore_skipped` | voľba obnovy ostala nastavená pri zdravej databáze |

Verziu app dáva obraz cez `GENESIS_APP_VERSION` (z `BUILD_VERSION`, teda z `config.yaml`).

## Zálohy Home Assistanta

App má `backup: cold`. Záloha Home Assistanta ju zastaví, skopíruje `/data` a spustí znova. Za behu by mohla zachytiť SQLite súbor v strede zápisu. Záloha HA nesie verziu app aj jej dáta, takže jej obnova vráti oboje naraz. Platí však to isté ako pri obnove vyššie, a Genesis to tu nevie zachytiť: obnovená záloha HA vráti aj kreditívy, ktoré sa po nej odobrali. Po obnove zálohy HA preto skontrolujte `GET /v1/credentials` a odoberte, čo už nemá platiť.

## Čo nie je hotové

- **Podpis obrazu.** Supervisor sťahuje `<image>:<version>` z GHCR cez TLS a overuje digest manifestu, nie podpis vydavateľa. Podpis cez Sigstore (cosign keyless) by do verejného transparentného logu zapísal digest a identitu repozitára a workflow. To je rozhodnutie vlastníka a v tomto kroku nie je urobené. Kontrola „neplatný balík sa nespustí“ je dnes splnená na úrovni databázy (nečitateľná alebo nepovolená schéma sa nespustí), nie na úrovni obrazu.
- **Samostatná jednotka bez HA** (ELYSIUM-478) bude potrebovať vlastný aktualizátor s overením podpisu balíka pred spustením. Tento modul je jeho databázová polovica.
- **Fyzické overenie na HA Green.** Aktualizácia na verziu so schémou 13, snímok v `/data/backups`, obnova poškodenej databázy a záznamy v audite sú overené testami v `core/src/upgrade.rs` a smoke testom obrazu. Na jednotke ich nikto neprešiel.
