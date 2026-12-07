# ELYSIUM-497: energetický plán

Krok 1 je meranie spotreby, krok 2 tarifa a náhľad plánu, krok 3 schválenie, denné vykonanie a vyhodnotenie plánu na skutočnej spotrebe.

## Krok 1: meranie spotreby

Akceptácia 497 žiada tri veci:
- plán je najprv náhľad,
- bezpečnostne dôležité zariadenie sa automaticky neobmedzí,
- výsledok meria skutočnú spotrebu a neistotu.

Bez merania sa nedá splniť ani jedna: plán by sľuboval úsporu, ktorú nikto nezmeria. Prvý krok preto dáva Genesis meranie spotreby. Plán a jeho vyhodnotenie budú stáť naň.

## Čo Genesis meria

Z Home Assistanta prijíma senzory (`sensor.*`) s `device_class`:

| `device_class` | Jednotky | Uloží sa ako |
| --- | --- | --- |
| `power` | `W`, `kW` | výkon vo W |
| `energy` | `Wh`, `kWh`, `MWh` | energia v kWh; `state_class` `total` alebo `total_increasing` znamená rastúce počítadlo |

Senzor s inou jednotkou alebo iným druhom sa nemeria vôbec. Odhadovať, čo jeho číslo znamená, by bolo horšie než ho nevidieť. Senzor nie je zariadenie na ovládanie a do inventára (`/v1/devices`) nepatrí.

**Priradenie k zariadeniu.** Senzor patrí ovládateľnému zariadeniu (`light.*`, `switch.*`), ktoré má v registri zariadení HA rovnaké `device_id`, napríklad zásuvka a jej meranie výkonu. Senzor sa nepriradí v troch prípadoch a dôvod je v odpovedi:
- nemá zariadenie v registri (`no_registry_device`, napríklad meranie celého domu),
- jeho zariadenie nemá nič ovládateľné (`no_controllable_device`),
- jeho zariadenie má viac ovládateľných častí, napríklad viacnásobná zásuvka s jedným meraním (`shared_by_several_devices`). Rozdeliť spotrebu medzi ne by bol odhad.

## Vzorky a retencia

Každých päť minút sa uloží posledná hodnota každého dostupného senzora (`energy_samples`). Senzor bez hodnoty alebo mimo spojenia s HA sa vynechá. Po strate spojenia s HA sa všetky merania označia ako neznáme, aby sa stará hodnota neuložila ako nová.

Vzorky sa držia **35 dní**, potom sa mažú. Priebeh spotreby prezrádza, kedy je niekto doma, preto sa neuchováva dlhšie, než plán a jeho vyhodnotenie potrebujú.

## Spotreba a jej neistota

`GET /v1/energy` (iba vlastník) vracia pre každé ovládateľné zariadenie jeho senzory a spotrebu za posledných 24 hodín a 7 dní. Nepriradené senzory sú zvlášť. Pri každom čísle je, nakoľko mu možno veriť:

| Pole | Význam |
| --- | --- |
| `kwh` | spotreba v pokrytej časti obdobia; `null`, keď sa nedá spočítať nič. **Nula sa nikdy nedopĺňa.** |
| `coverage` | podiel obdobia, ktorý meranie naozaj pokrýva (0–1) |
| `complete` | pokrytie aspoň 95 % |
| `method` | `energy_counter`: rozdiel počítadla, meria aj medzi vzorkami. `power_integration`: súčet výkonu v čase, iba medzi vzorkami najviac 15 minút od seba. |
| `gaps` | pri výkone medzery nad 15 minút, ktoré sa nezapočítali |
| `resets` | pri počítadle návraty na nižšiu hodnotu; spotreba v tom úseku je spodná hranica |

Ak má zariadenie počítadlo energie, je v zozname senzorov prvé a spotreba sa počíta z neho.

Citlivé zariadenia (`sensitive_devices` v nastaveniach app) majú `safety_critical: true`. Plán ich nikdy automaticky neobmedzí.

## Krok 2: tarifa a náhľad plánu

### Tarifa

Ceny zadáva vlastník (`PUT /v1/energy/tariff`, `GET` ju vráti). Genesis ich nesťahuje z cudzej služby. Príklad dvojtarify:

```json
{
  "currency": "EUR",
  "periods": [
    {"name": "nízka", "price_per_kwh": 0.10, "days": [1,2,3,4,5,6,7], "from": "22:00", "to": "06:00"},
    {"name": "vysoká", "price_per_kwh": 0.20, "days": [1,2,3,4,5,6,7], "from": "06:00", "to": "22:00"}
  ]
}
```

Pravidlá tarify:
- Hodiny sú celé (`HH:00`) a v **miestnom čase domácnosti**. Časové pásmo sa berie z konfigurácie HA, takže letný a zimný čas posúvajú hodiny správne.
- Dni sú 1 (pondelok) až 7 (nedeľa) a označujú deň začiatku pásma. Pásmo `22:00`–`06:00` v pondelok pokrýva aj utorňajšie ráno.
- Prekrývajúce sa pásma sa odmietnu (422 `invalid_tariff`). Tá istá hodina by mala dve ceny a plán by náhodne vybral jednu.
- Hodina bez pásma ostane bez ceny a plán ju nepoužije. Odpoveď hovorí `priced_hours` zo 168 a `complete`.

### Náhľad plánu

`POST /v1/energy/plan/preview` (iba vlastník) s výberom zariadení:

```json
{"devices": [{"device_id": "ha:switch.boiler", "run_hours_per_day": 3, "allowed_from": "20:00", "allowed_to": "07:00"}]}
```

`run_hours_per_day` je komfort: koľko hodín denne musí zariadenie bežať. Voliteľné okno určuje, kedy smie bežať. **Náhľad nič nezapína ani nevypína** (`preview: true`).

Hodiny sa vyberajú po **plánovacích dňoch**. Plánovací deň je okno zariadenia, ktoré v ten deň začína; bez okna celý miestny deň. Okno `20:00`–`07:00` v pondelok teda pokrýva aj utorňajšie ráno. V každom plánovacom dni sa vyberie `run_hours_per_day` najlacnejších hodín s cenou, pri rovnakej cene skoršia. Hodina, ktorú letný čas preskočí, neexistuje; hodina, ktorú zimný čas zopakuje, je v dni dvakrát.

`slots` v náhľade sú hodiny, ktoré by sa po schválení vykonali v najbližších 24 hodinách. Vyberá ich tá istá funkcia ako pri vykonaní, takže náhľad ukazuje presne to, čo sa stane. Cena za deň je priemer najbližších siedmich plánovacích dní, lebo tarifa sa môže líšiť podľa dňa.

| Výsledok | Kedy |
| --- | --- |
| `excluded` / `safety_critical` | citlivé zariadenie. **Neobmedzí sa nikdy**, ani keď ho vlastník vyberie. |
| `excluded` / `not_controllable` | zariadenie nie je v inventári alebo sa nedá ovládať |
| `excluded` / `not_measured` | nemá meranie. Úspora bez merania by bola sľub, ktorý sa nedá vyhodnotiť. |
| `excluded` / `not_enough_priced_hours` | niektorý z najbližších siedmich plánovacích dní má v okne menej hodín s cenou, než zariadenie potrebuje. Taký deň by zariadenie nezaplo vôbec. |
| `planned` | hodiny (`slots`), výkon za behu, plánovaná energia a cena za deň, porovnanie a úspora |

**Úspora** sa počíta na **tej istej energii**, ktorá sa iba presunie do iných hodín:

`úspora = plánovaná kWh × (priemerná cena, za akú zariadenie odoberalo za posledných 7 dní − priemerná cena vybraných hodín)`

Plán nesľubuje, že zariadenie spotrebuje menej. Výkon za behu je priemer vzoriek výkonu aspoň 10 W (`power_samples`). Bez senzora výkonu sa berie denná spotreba z počítadla delená hodinami behu (`energy_counter`).

**Istota** (`confidence`):
- `measured`: meranie pokrýva aspoň polovicu týždňa, aspoň 90 % nameranej energie má cenu podľa tarify a výkon je z aspoň 12 bežiacich vzoriek;
- `low`: niečo z toho chýba;
- `none`: nie je s čím porovnať.

Pri porovnaní (`baseline`) je `coverage` aj `priced_share`.

Kódy chýb: 409 `energy_tariff_missing` (tarifa nie je), 409 `time_zone_unknown` (HA ešte neposlalo časové pásmo), 422 `invalid_plan_request`.

## Krok 3: schválenie, vykonanie a vyhodnotenie

### Schválenie

`PUT /v1/energy/plan` (iba vlastník) má rovnaké telo ako náhľad. Genesis spraví náhľad znova a schváli ho, iba ak **žiadne zariadenie nie je vylúčené**. Inak vráti 409 `energy_plan_not_approvable` so zariadeniami a dôvodmi v `detail`. Čiastočné schválenie by schválilo iné zariadenia, než si vlastník myslí.

Platí najviac jeden plán. Nové schválenie predchádzajúci plán ukončí ako `replaced`. `DELETE /v1/energy/plan` plán zastaví a **zariadenia nechá, ako sú**: zastavený plán už nesmie nič prepnúť, ani späť. Schválený náhľad sa uloží s plánom (`approved_preview`) a vyhodnotenie z neho berie očakávanú úsporu.

Prečo nie cez pravidlá ELYSIUM-503: hodiny plánu sa menia s tarifou, s dňom v týždni aj so zmenou času a pravidlo by sa muselo každý deň schvaľovať znova. Plán je samostatné schválenie s vlastným auditom. Povely posiela tou istou cestou ako panel a pravidlá.

### Vykonanie

Runner sa každých 30 sekúnd pozrie na rozvrh plánovacích dní okolo dneška. Nadväzujúce hodiny, aj cez hranicu dní, spojí do behov. Na začiatku behu zariadenie **zapne**, na konci **vypne**:

- Povel ide cez `run_power_command`, teda cez ledger povelov s idempotenciou a dôkazmi. Aktér je `automation` s `actor_id` = `plan_id`, korelácia je tiež `plan_id`. Idempotenčný kľúč je plán, zariadenie, čas a smer, takže reštart prechod nepošle druhýkrát.
- **Medzi prechodmi Genesis nerobí nič.** Ručnú zmenu v strede behu nepretláča; platí až do ďalšieho prechodu.
- **Prechod sa nevykoná neskoro.** Keď Genesis v jeho čase nebežala a od neho ubehlo viac ako 10 minút (`grace_minutes`), zapíše sa ako `missed`.
- Prechody pred schválením a pred poslednou zmenou tarify sa neberú. Nová tarifa platí od ďalšieho prechodu a jej staré hodiny sa netvária ako vynechané.
- Pred každým povelom sa znova overí, či zariadenie medzitým nie je citlivé a či schvaľovateľ ešte má prístup vlastníka (po obnove zo zálohy sa spárované prístupy rušia).

| `outcome` | Význam |
| --- | --- |
| `sent` | povel prijal ledger; `command_status` je jeho stav teraz, aj s neskorším potvrdením |
| `pending` | záznam vznikol pred povelom a Genesis spadla skôr, než sa dozvedela výsledok. Prechod sa druhýkrát nepošle, stav povelu je v ledgeri. |
| `skipped` | nič sa neposlalo; `reason` je `safety_critical`, `approver_revoked`, `ha_not_configured`, `not_controllable` alebo `device_unavailable` |
| `missed` | Genesis v čase prechodu nebežala alebo nemala tarifu či časové pásmo |
| `unknown` | výsledok povelu sa nedá dokázať (chyba ledgeru počas odoslania) |

Záznamy prechodov sa mažú po 35 dňoch ako vzorky. Povely samé ostávajú v ledgeri povelov.

`GET /v1/energy/plan` vracia plán, rozvrh na dnešný a zajtrajší plánovací deň (`schedule` s časmi zapnutia a vypnutia v miestnom čase), posledných 100 prechodov a vyhodnotenie. Bez platného plánu 404 `energy_plan_missing`.

### Vyhodnotenie

Pre každé zariadenie plánu porovná **týždeň pred schválením** (`before`) s **celými miestnymi dňami po ňom** (`after`, najviac 28 dní). Neúplný deň by spotrebu skreslil podľa toho, či doň padol beh. 28 dní preto, aby sa týždeň pred schválením ešte zmestil do 35-dňovej retencie.

Obe obdobia sa oceňujú **súčasnou tarifou**. Rozdiel je teda iba z presunu spotreby, nie zo zmeny cien.

| Pole | Význam |
| --- | --- |
| `savings_per_day` | priemer denných úspor `(cena pred − cena v deň) × kWh v deň` za dni, ktoré meranie pokrýva aspoň z polovice |
| `savings_per_day_min`, `_max` | najmenšia a najväčšia denná úspora. Je to rozptyl dní, nie interval spoľahlivosti. |
| `days_measured` | koľko dní do priemeru vstúpilo |
| `kwh_per_day_change` | zmena spotreby za deň. Plán nesľubuje menej energie; toto ukáže, či zariadenie nezačalo bežať inak. |
| `expected_savings_per_day` | úspora, ktorú ukázal schválený náhľad |
| `adherence` | koľko prechodov sa potvrdilo, ostalo nepotvrdených, preskočilo alebo vynechalo |
| `confidence` | `measured`, keď `limits` je prázdne; `low`, keď nie; `none`, keď niet čo porovnať |

`limits` hovoria, čo istotu znižuje:

| Hodnota | Kedy |
| --- | --- |
| `not_measured` | zariadenie už nemá meranie |
| `no_measurement_before`, `before_coverage_low`, `before_unpriced` | týždeň pred schválením nie je zmeraný, je zmeraný menej ako z polovice, alebo menej ako 90 % jeho energie má cenu |
| `another_plan_before` | v týždni pred schválením platil iný plán, takže porovnanie je plán proti plánu |
| `few_days_after` | po schválení sú zmerané menej ako 3 dni |
| `after_unpriced` | menej ako 90 % energie po schválení má cenu |
| `tariff_changed_after_approval` | tarifa sa po schválení zmenila. Úspora v súčasných cenách nie je to, čo domácnosť naozaj zaplatila. |
| `plan_not_followed` | niektorý prechod sa preskočil, vynechal alebo nemá potvrdenie |

## Čo nie je overené

Na pilotnom HA Green zatiaľ nie je overené:
- senzory z konkrétnych zásuviek,
- skutočná retencia na jednotke,
- časové pásmo z konfigurácie Green,
- celý deň plánu na skutočnej zásuvke.

Overené sú testy v `core/src/energy.rs`, `core/src/energy_plan.rs`, `core/src/energy_run.rs` a `core/src/ha.rs`. K tomu test v `core/src/main.rs`, ktorý plán schváli cez HTTP a prechody pošle do falošného Home Assistanta.
