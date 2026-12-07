# ELYSIUM-497: energetický plán, krok 1 – meranie spotreby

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

## Ďalšie kroky 497

1. **Tarifa:** ceny po hodinách a dňoch, ktoré zadá vlastník, napríklad dvojtarifa. Genesis nebude sťahovať ceny z cudzej služby.
2. **Náhľad plánu:**
   - posun alebo obmedzenie zariadení do lacnejších hodín iba v hraniciach schválených pravidiel a komfortu, ktorý určí vlastník;
   - citlivé zariadenia sa vynechajú s dôvodom;
   - odhad úspory z nameranej spotreby, s neistotou podľa pokrytia.
3. **Vyhodnotenie:** po schválení plánu porovná skutočnú spotrebu pred plánom a po ňom s tým istým `coverage`.

## Čo nie je overené

Senzory z konkrétnych zásuviek na pilotnom HA Green ani skutočná retencia na jednotke. Overené sú testy v `core/src/energy.rs` a `core/src/ha.rs`.
