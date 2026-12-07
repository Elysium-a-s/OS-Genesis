# ELYSIUM-481: migrácia z Home Assistanta

Krok 1 je náhľad migrácie, ktorý nič nemení. Krok 2 je presun so schválením a návratom. Presun zariadení z HA na vlastný adaptér čaká na natívny adaptér (ELYSIUM-476).

## Krok 1: náhľad, ktorý nič nemení

`GET /v1/migration/ha/preview` (iba vlastník) prečíta z Home Assistanta stavy entít a konfiguráciu automatizácií a povie, čo by sa z nich dalo preniesť do Genesis.

**Nič nemení.** Z HA číta iba cez `get_states` a `automation/config`. Do HA nič neposiela a automatizáciu nevypína. V Genesis nič nezapíše: nevznikne pravidlo, spúšťač ani povel. Odpoveď má vždy `preview: true`. Automatizácie sa čítajú pri každom náhľade znova a neukladajú sa.

### Inventár

| Pole | Význam |
| --- | --- |
| `domains` | počet entít podľa domény HA a čo s nimi Genesis vie: `power` (zapnúť a vypnúť), `energy_measurement` (senzor výkonu alebo energie) alebo `none` |
| `devices` | každá ovládateľná entita (`light.*`, `switch.*`) s identifikátorom v Genesis, zariadením v registri HA a príznakom citlivého zariadenia |
| `device_duplicates` | ovládateľné entity, ktoré patria tomu istému zariadeniu v registri HA. Jeden prístroj má dva koncové body a pravidlo by ho mohlo prepnúť dvakrát. Zlúčenie rieši fyzická identita (ELYSIUM-347). |

Keď sa registre HA nedali prečítať celé, `registry_partial` je `true` a duplicity môžu chýbať.

### Automatizácie

Každá automatizácia dostane `status`:

| `status` | Význam |
| --- | --- |
| `importable` | dá sa presne preložiť na pravidlo Genesis. Pravidlo je v `rule` vo formáte prenosného pravidla, takže ho import (`POST /v1/plans/import/preview`) vie ukázať ako ďalší náhľad. |
| `duplicate` | robí to isté ako schválené pravidlo Genesis alebo iná automatizácia HA; `duplicate_of` povie ktoré |
| `not_importable` | niečo z nej Genesis nevie; `missing` vymenuje každú takú časť |
| `config_unavailable` | HA konfiguráciu nevydal. Genesis si ju nedomýšľa. |

Preklad je **celý alebo žiadny**. Pravidlo, ktoré by stratilo podmienku, oneskorenie alebo jas, by robilo niečo iné než automatizácia v HA, a preto sa neponúkne.

Čo sa preloží:
- **spúšťač:** jeden, `state` alebo `device` (`turned_on`/`turned_off`) na jednej ovládateľnej entite so stavom `on` alebo `off`,
- **podmienky:** `state` na ovládateľnej entite so stavom `on` alebo `off`,
- **akcie:** `light.*`, `switch.*` alebo `homeassistant.turn_on`/`turn_off` na menovaných entitách, alebo akcia zariadenia `turn_on`/`turn_off`. Viac entít sú kroky v poradí, v akom ich vykoná HA.

Časť vypnutá v HA (`enabled: false`) sa nevykonáva, preto sa neprekladá a nechýba. Starý (`trigger`, `condition`, `action`, `platform`, `service`) aj nový zápis (`triggers`, `conditions`, `actions`) sa čítajú rovnako.

`missing[].reason`:

| Dôvod | Prečo to Genesis nevie |
| --- | --- |
| `recurring_time_trigger` | Genesis má iba jednorazový čas. Opakovaný čas by sa preložil na pravidlo, ktoré by prebehlo raz. |
| `sun_trigger`, `numeric_trigger`, `template`, `unsupported_trigger` | taký spúšťač Genesis nemá |
| `several_triggers`, `no_trigger` | pravidlo Genesis má práve jeden spúšťač |
| `state_trigger_option`, `state_condition_option` | `from`, `for`, `attribute` a podobné voľby |
| `not_a_power_state`, `several_states` | stav iný ako `on`/`off` alebo viac stavov naraz |
| `unsupported_entity`, `several_entities`, `entity_registry_reference` | entita, ktorú Genesis neovláda, viac entít v spúšťači, alebo odkaz cez identifikátor registra, ktorý náhľad zatiaľ nerozlišuje |
| `unsupported_condition`, `inline_condition` | iná podmienka, alebo podmienka v strede akcií |
| `service_data` | jas, farba, prechod alebo iné údaje by sa stratili |
| `toggle` | prepnutie závisí od stavu v čase behu; pravidlo Genesis nastavuje hodnotu |
| `area_or_device_target` | cieľ podľa miestnosti, zariadenia alebo štítku |
| `unsupported_service`, `unsupported_device_action`, `unsupported_action` | iná služba, oneskorenie, čakanie, vetvenie, scéna alebo udalosť |
| `too_many_conditions`, `too_many_steps`, `no_action` | pravidlo Genesis unesie najviac 16 podmienok a 32 krokov a aspoň jeden krok |
| `device_not_in_genesis` | zariadenie nie je v inventári Genesis |
| `safety_critical_device` | krok prepína citlivé zariadenie. Genesis by také pravidlo pri každom spustení odmietla. |
| `managed_by_elysium` | automatizáciu si v HA vytvára a maže server Elysium (strážca reštrikcie, relock): entita `automation.elysium_*` alebo konfigurácia s `id` `elysium_*`. Presun by ju vypol a reštrikcia by prestala platiť. |
| `invalid_rule` | preklad neprešiel kontrolou prenosného pravidla |

Náhľad prečíta najviac 500 automatizácií (`automations_truncated`). Celé čítanie z HA musí skončiť do 20 sekúnd, inak 503 `ha_unavailable`. Bez prepojenia na HA je odpoveď 409 `ha_not_configured`, pri odmietnutom prihlásení 502 `ha_refused`.

Každá automatizácia s konfiguráciou má aj `fingerprint`: odtlačok jej mena a konfigurácie. Presun ho žiada späť.

## Krok 2: presun so schválením a návratom

### Presun

`POST /v1/migration/ha/move` (iba vlastník) s automatizáciami a odtlačkami z náhľadu:

```json
{"automations": [{"entity_id": "automation.lights_off", "fingerprint": "9f2c…"}]}
```

**Potvrdenie je odtlačok.** Genesis prečíta HA znova a presun spraví, iba ak pre **každú** vybranú automatizáciu platí:
- je `importable`,
- jej odtlačok sa zhoduje s náhľadom,
- je v HA zapnutá,
- ešte nie je presunutá.

Inak vráti 409 `migration_not_confirmable` s dôvodom pri každej (`changed_since_preview`, `already_moved`, `disabled_in_ha`, `not_found` alebo stav z náhľadu) a **nezmení nič**. Vypnutá automatizácia by v Genesis začala bežať, preto sa nepresúva. Najviac 50 automatizácií naraz.

Potom pre každú automatizáciu zvlášť:

1. Genesis schváli pravidlo tou istou cestou ako `POST /v1/plans/approve`. Kontroluje vlastníka, zariadenia a citlivé zariadenia a zaregistruje spúšťač. `plan_id` je `ha:<entity_id>`. Rovnaký obsah dostane rovnakú revíziu, iný ďalšiu, takže schválená revízia sa nikdy neprepíše.
2. Až potom v HA vypne automatizáciu (`automation.turn_off`) a stav overí novým čítaním z HA.

Prečo v tomto poradí: pravidlo hodnotu nastavuje, neprepína. Krátke prekrytie, keď bežia obe, je preto neškodné. Opačné poradie by nechalo okno, v ktorom nebeží nič.

| Výsledok | Kedy | Čo platí |
| --- | --- | --- |
| `moved` | HA potvrdil vypnutie | beží pravidlo Genesis |
| `moved` s `ha_state_unverified` | volanie odišlo, ale vypnutie sa nedá dokázať | pravidlo ostáva. Dve kópie nastavia tú istú hodnotu, žiadna by nenastavila nič. Stav v HA treba skontrolovať. |
| `move_failed` (`ha_refused`, `ha_unavailable`) | HA vypnutie odmietol alebo nebol dostupný | spúšťač v Genesis sa hneď zruší a beží automatizácia v HA |
| `not_moved` (`rule_refused`) | Genesis pravidlo neschválila | nič sa nezmenilo |

### Návrat

`POST /v1/migration/ha/return` (iba vlastník) s `{"entity_ids": ["automation.lights_off"]}`. Ak niektorá automatizácia nie je presunutá, vráti 409 `migration_not_confirmable` s `not_moved` a nezmení nič.

Návrat ide v opačnom poradí: automatizácia sa v HA **najprv zapne** a overí, až potom sa v Genesis zruší spúšťač. Ani chvíľu teda nebeží nič. Keď HA zapnutie neprijme alebo sa nedá overiť, pravidlo v Genesis ostáva (`not_returned`).

**Bez straty pravidiel:**
- schválené pravidlo ostáva v histórii Genesis,
- automatizácia v HA sa iba vypína a zapína, nikdy nemaže ani neprepisuje,
- história spustení ostáva.

### História

`GET /v1/migration/ha/moves` (iba vlastník) vracia posledných 200 presunov, najnovší prvý. Pri každom je `move_id`, automatizácia, pravidlo s revíziou, stav (`moving`, `moved`, `move_failed`, `returned`), kto a kedy. `moving` znamená, že pravidlo je schválené a HA sa ešte nevypol, napríklad keď Genesis spadla v strede presunu. Aj taký presun sa dá vrátiť.

### Obnova a návrat verzie

Záznamy presunov sú v ledgeri (schéma 14). Záloha Genesis staršia ako presun o ňom nevie: po jej obnove pravidlo v Genesis chýba a automatizácia v HA je stále vypnutá. **Po obnove zálohy skontrolujte v HA vypnuté automatizácie** a zapnite tie, ktoré presun vypol. Konfigurácia v HA ostala celá. Binár so schémou 13 tabuľku presunov zahodí, ale pravidlá v Genesis aj vypnuté automatizácie v HA ostanú, ako boli.

## Čo nie je overené

Na pilotnom HA Green zatiaľ nie je overené:
- že token app smie volať `automation/config` a `automation.turn_off`/`turn_on`,
- ako vyzerajú skutočné automatizácie domácnosti,
- celý presun a návrat jednej automatizácie so skutočným svetlom.

Overené sú testy v `core/src/ha_migration.rs` (preklad, duplicity, dôvody, odtlačok a záznamy presunu) a v `core/src/main.rs` (HTTP proti falošnému HA). HTTP testy overia:
- náhľad nič neposlal ani nezapísal,
- zlý odtlačok nezmení nič,
- presun vypne automatizáciu a zaregistruje pravidlo,
- návrat ju zapne a spúšťač zruší pri zachovanom schválení,
- odmietnutie z HA zruší pravidlo.
