# ELYSIUM-497: energetický plán

Krok 1 je meranie spotreby, krok 2 tarifa a náhľad plánu. Krok 3, vyhodnotenie plánu na skutočnej spotrebe, ešte nie je.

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

`run_hours_per_day` je komfort: koľko hodín denne musí zariadenie bežať. Voliteľné okno určuje, kedy smie bežať. Náhľad vyberie na najbližších 24 hodín najlacnejšie hodiny v okne. **Nič nezapína ani nevypína** (`preview: true`).

| Výsledok | Kedy |
| --- | --- |
| `excluded` / `safety_critical` | citlivé zariadenie. **Neobmedzí sa nikdy**, ani keď ho vlastník vyberie. |
| `excluded` / `not_controllable` | zariadenie nie je v inventári alebo sa nedá ovládať |
| `excluded` / `not_measured` | nemá meranie. Úspora bez merania by bola sľub, ktorý sa nedá vyhodnotiť. |
| `excluded` / `not_enough_priced_hours` | okno má menej hodín s cenou, než zariadenie potrebuje |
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

## Krok 3: vyhodnotenie (ďalej)

Po tom, čo plán začne naozaj riadiť zariadenia, porovná skutočnú spotrebu a cenu pred plánom a po ňom s rovnakým `coverage`. Patrí k tomu aj spúšťanie plánu cez schválené pravidlá. Dnešné triggery sú jednorazové, takže denný plán potrebuje opakovaný časový trigger.

## Čo nie je overené

Senzory z konkrétnych zásuviek na pilotnom HA Green, skutočná retencia na jednotke ani časové pásmo z konfigurácie Green. Overené sú testy v `core/src/energy.rs`, `core/src/energy_plan.rs` a `core/src/ha.rs`.
