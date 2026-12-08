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

## Podpísanie a postupné vydanie obrazu

Workflow `ha-app.yml` najprv zostaví ARM64 obraz, spustí smoke test a uloží
presne tento obraz ako artifact. Až samostatný job na `main` ho načíta a má
právo publikovať do GHCR. Značka `sha-<commit>` sa vytvorí prvá. Workflow z
registra odčíta jej digest, podpíše **tento digest** cez Sigstore keyless a
overí podpis s presnou identitou
`https://github.com/Elysium-a-s/OS-Genesis/.github/workflows/ha-app.yml@refs/heads/main`
a issuerom `https://token.actions.githubusercontent.com`. Až po úspešnej
kontrole vznikne značka verzie z `config.yaml`; existujúca značka sa neprepisuje.
Podpis nezávisí od dlhodobého súkromného kľúča. Digest a identita workflow sú
zapísané vo verejnom transparentnom logu Sigstore.

Toto je brána **publikovania**, nie vynútenie podpisu pri inštalácii. Home
Assistant Supervisor sťahuje obraz podľa značky verzie a v tomto pilote
samostatne nekontroluje identitu podpisu Cosign. Pred inštaláciou alebo
aktualizáciou možno overiť digest vydanej značky a podpis príkazom:

```bash
image=ghcr.io/elysium-a-s/os-genesis-pilot
version='<vydaná podpísaná verzia>'
digest="$(docker buildx imagetools inspect "$image:$version" --format '{{json .Manifest}}' | jq -er .digest)"
cosign verify "$image@$digest" \
  --certificate-identity 'https://github.com/Elysium-a-s/OS-Genesis/.github/workflows/ha-app.yml@refs/heads/main' \
  --certificate-oidc-issuer 'https://token.actions.githubusercontent.com'
```

Značka verzie sa pri tejto kontrole musí vzťahovať na digest, ktorý sa
skutočne nainštaluje. Samostatný Linux aktualizátor v ELYSIUM-478 bude musieť
overenie vykonať **pred** spustením kandidáta a odmietnuť chýbajúci alebo
nesprávny podpis. Bez tejto časti nie je splnené „neplatný balík sa nespustí“
na samostatnom hardvéri.

## Zálohy Home Assistanta

App má `backup: cold`. Záloha Home Assistanta ju zastaví, skopíruje `/data` a spustí znova. Za behu by mohla zachytiť SQLite súbor v strede zápisu. Záloha HA nesie verziu app aj jej dáta, takže jej obnova vráti oboje naraz. Platí však to isté ako pri obnove vyššie, a Genesis to tu nevie zachytiť: obnovená záloha HA vráti aj kreditívy, ktoré sa po nej odobrali. Po obnove zálohy HA preto skontrolujte `GET /v1/credentials` a odoberte, čo už nemá platiť.

## Overenie na HA Green (asi 15 minút)

Postup potrebuje HA Green s Genesis `0.1.8`, notebook s `curl` a `jq` a premennú `g` z kroku 1 v [ELYSIUM-503](ELYSIUM-503-overenie.md) (prístup cez Ingress s `write_token`).

1. **Záloha HA pred aktualizáciou.** *Nastavenia → Systém → Zálohy → Vytvoriť zálohu → Čiastočná → OS Genesis Pilot.* Na `0.1.8` ešte nie je `backup: cold`, takže túto zálohu berte ako poistku, nie ako test.
2. **Aktualizácia na `0.1.9`.** *Nastavenia → Doplnky → OS Genesis Pilot → Aktualizovať.* Ak sa aktualizácia neponúka, v obchode doplnkov dajte *⋮ → Skontrolovať aktualizácie*. V logu app má byť `database start event` s `first_recorded`.
3. **Audit a snímok:**

   ```bash
   g v1/system/releases | jq '{app_version, schema_version, downgrade_floor, events: [.events[] | {event, previous_app_version, schema_from, artifact}]}'
   g v1/backup | jq '[.[] | {name, kind, schema_version}]'
   g health | jq .version
   ```

   Očakávané: `app_version` a `health.version` sú `0.1.9`, `schema_version` je 13 a jedna udalosť `first_recorded` má `schema_from` 12 a `artifact` `genesis-ledger-pre-update-v12-…`. Ten istý súbor je v zálohách s `kind: pre_update` a `schema_version: 12`.
4. **Reštart nepíše nič.** *Reštartovať* app a znova `g v1/system/releases`: udalostí je rovnako ako v kroku 3.
5. **Studená záloha HA.** Vytvorte čiastočnú zálohu app ako v kroku 1. V logu app má byť zastavenie a nový štart. Ďalší `g v1/system/releases` nesmie mať novú udalosť, lebo verzia sa nezmenila.
6. **Voľba obnovy pri zdravej databáze.** Do `restore_backup` zadajte meno snímky z kroku 3, uložte a reštartujte. Očakávané: app beží, povely ani prístupy sa nezmenili (`g v1/credentials`) a v audite pribudne jedna udalosť `restore_skipped`. Po ďalšom reštarte už nepribudne žiadna. Potom voľbu vymažte.

Do Jiry patria výstupy krokov 3, 4 a 6, verzia HA a poznámka, či záloha HA v kroku 5 app naozaj zastavila. Tokeny ani cookie `ingress_session` do Jiry nedávajte.

Obnovu poškodenej databázy a návrat na staršiu verziu na jednotke takto overiť nejde. Databáza app v `/data` nie je dostupná z doplnku Terminal & SSH a návrat potrebuje verziu, ktorá hranicu návratu už pozná. Obe cesty pokrývajú testy v `core/src/upgrade.rs`.

## Čo nie je hotové

- **Vynútenie podpisu pri sťahovaní.** Publikačná brána podpis overí pred vydaním značky verzie, ale Supervisor ho pri sťahovaní sám nekontroluje. Neplatný balík sa dnes odmietne na úrovni databázy (schéma a integrita), nie ako obraz pred štartom.
- **Samostatná jednotka bez HA** (ELYSIUM-478) bude potrebovať vlastný aktualizátor s overením podpisu balíka pred spustením. Tento modul je jeho databázová polovica.
- **Fyzické overenie na HA Green.** Postup je vyššie a zatiaľ ho nikto neprešiel.
