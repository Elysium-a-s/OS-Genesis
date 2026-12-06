# ELYSIUM-503: overenie na Home Assistant Green

Automatické testy overujú opakovanie povelu, kompenzáciu aj spúšťanie z triggerov proti simulovanému Home Assistantovi. Tento postup overí to isté na skutočnom HA Green so skutočnými zariadeniami. Trvá asi 30 minút.

## Čo treba

- **OS Genesis Pilot 0.1.6** alebo novší, prvá verzia s ELYSIUM-503. Vo verzii `0.1.7` pribudli náhľad scény (`POST /v1/plans/preview`) a vysvetlenie stavu (`GET /v1/devices/{id}/explanation`). Aktualizuje sa v *Nastavenia → Doplnky → OS Genesis Pilot → Aktualizovať*. Ak sa aktualizácia neponúka, v obchode doplnkov daj *⋮ → Skontrolovať aktualizácie*.
- **Dve bezpečné svetlá alebo zásuvky** (doména `light` alebo `switch`). Ďalej sa volajú **A** a **B**. Nepoužívaj nič, čo nesmie samo cvaknúť, teda kotol, zámok ani bránu.
- **Notebook v tej istej sieti** s `curl` a `jq`.
- **`write_token`** z nastavení Genesis app. Token ani cookie nikam neposielaj a neukladaj do Gitu ani Jiry.

## Krok 0: dva testovacie prepínače bez hardvéru

Do `configuration.yaml` v HA pridaj:

```yaml
template:
  - switch:
      # Povel prijme, ale stav sa nikdy nezmení: Genesis po 8 s nevie výsledok (unknown).
      - name: "Genesis test neisty"
        unique_id: genesis_test_neisty
        state: "{{ false }}"
        turn_on:
          - delay: 0
        turn_off:
          - delay: 0
      # Povel HA odmietne: služba neexistuje (failed, provider_rejected).
      - name: "Genesis test odmietnuty"
        unique_id: genesis_test_odmietnuty
        state: "{{ false }}"
        turn_on:
          - action: genesis_test.neexistuje
        turn_off:
          - action: genesis_test.neexistuje
```

Potom daj *Vývojárske nástroje → YAML → Šablónové entity → Znovu načítať*. Mali by vzniknúť `switch.genesis_test_neisty` a `switch.genesis_test_odmietnuty`. Ak HA hlási chybu konfigurácie, zapíš si jej text.

## Krok 1: prístup k API cez Ingress

API Genesis počúva len cez HA Ingress, port na hostiteľovi nie je otvorený. Prístup cez Ingress potrebuje dve hodnoty z prehliadača:

1. V HA otvor *OS Genesis Pilot → OPEN WEB UI*. **Túto kartu nechaj otvorenú**, inak vyprší Ingress relácia.
2. Pravý klik do panelu → *Preskúmať* (DevTools).
   - V záložke *Elements* nájdi `<iframe src="/api/hassio_ingress/…/">`. Cesta `/api/hassio_ingress/…/` je `ENTRY`.
   - V *Application → Cookies* (Safari: *Úložisko → Cookies*) skopíruj hodnotu `ingress_session`. To je `SESSION`.

V termináli:

```bash
HA=http://homeassistant.local:8123
ENTRY='/api/hassio_ingress/SEM_DOPLN/'
SESSION='SEM_DOPLN'
TOKEN='SEM_DOPLN_write_token'

g() { curl -sS -b "ingress_session=$SESSION" -H "Authorization: Bearer $TOKEN" \
      -H 'Content-Type: application/json' -w '\nHTTP %{http_code}\n' "$HA$ENTRY$1" "${@:2}"; }

g v1/me        # očakávané: role owner, HTTP 200
g v1/devices   # nájdi device_id svetiel A, B a testovacích prepínačov
```

Doplň ID zariadení podľa výstupu `v1/devices`:

```bash
A='ha:light.SEM_DOPLN'
B='ha:light.SEM_DOPLN'
NEISTY='ha:switch.genesis_test_neisty'
ODMIETNUTY='ha:switch.genesis_test_odmietnuty'

# Dvojkrokový manuálny plán: krok A zapne A, krok B zapne $2 s politikou $3.
run() { jq -n --arg run "$1" --arg a "$A" --arg b "$2" --arg pol "$3" '{run_id:$run, plan:{
  schema_version:"1.0", kind:"rule_plan", household_id:"pilot-home", plan_id:"plan:test-503", revision:1,
  actor:{actor_type:"user",actor_id:"pilot-owner"}, trigger:{type:"manual"}, conditions:[],
  steps:[
    {step_id:"step:a",device_id:$a,capability_id:"power",operation:"set",value:true,depends_on:[],
     required_role:"member",requires_confirmation:false,on_failure:"stop"},
    {step_id:"step:b",device_id:$b,capability_id:"power",operation:"set",value:true,depends_on:["step:a"],
     required_role:"member",requires_confirmation:false,on_failure:$pol}]}}' \
  | g v1/plans/run -X POST -d @- | tee "$1.json"; }
```

Každý výsledok sa uloží do `<run_id>.json`. Tieto súbory sú dôkaz pre Jiru a neobsahujú tokeny.

## Testy

Pred každým testom vypni A aj B v HA aplikácii. Každý beh potrebuje nové `run_id`.

| # | Čo urobíš | Čo musí platiť |
| --- | --- | --- |
| T1 Úspech | `run run:t1 "$B" stop` | `state: completed`, oba kroky `device_confirmed`, A aj B svietia. |
| T2 Neistý výsledok | `run run:t2 "$NEISTY" stop` (trvá ~8 s) | `state: unknown`, `step:b` je `unknown`, `actions` je prázdne (nič sa neopakovalo), `incidents[0].reason = step_result_unverified`. A ostane zapnuté (`stop` nič nevracia). `g v1/alerts` ho ukazuje v `critical`. |
| T3 Kompenzácia | `run run:t3 "$ODMIETNUTY" compensate` | `state: compensated`, `step:b` je `failed`, `actions[0]` je `compensation` na `step:a` s `device_confirmed`. A sa zapne a hneď vypne. Bez incidentu. |
| T4 Cudzia zmena | `run run:t4 "$NEISTY" compensate`. Keď sa A zapne, do 8 s ho v HA aplikácii **vypni a znova zapni**. | `state: unknown`, `actions[0]` je `compensation_skipped` s `detail: foreign_change`. A **ostane zapnuté**, ako si ho nechal. Incident `compensation_unsafe:foreign_change`. |
| T4b | To isté ako T4, ale A len **vypni**. | `detail: state_changed`, A ostane vypnuté. |
| T4c | `run run:t4c "$NEISTY" compensate` a na nič nesiahaj. | `actions[0]` je `compensation` s `device_confirmed`, A sa vráti na vypnuté. `state: unknown` s incidentom `step_result_unverified`: výsledok kroku B sa nedal overiť. |
| T5 Výpadok HA | *Nastavenia → Systém → ⋮ → Reštartovať Home Assistant* a **hneď** `run run:t5 "$B" stop`. | Jedno z dvoch: plán sa odmietne pred odoslaním (HTTP 409/422/503), alebo `state: failed` s dvoma akciami `retry` (`failed`). V `g 'v1/commands?limit=10'` majú povely dôvod `ha_unavailable`. **Keď HA nabehne, A ani B sa samy nezmenia** (počkaj minútu). |

Ak T3 skončí inak, lebo HA volanie neexistujúcej služby neodmietne, kompenzáciu potvrdzuje T4c. Výstup T3 si odlož.

Incidenty po testoch zavri:

```bash
g v1/alerts
g "v1/plans/incidents/plan_run_uncertain:run:t2/resolve" -X POST   # HTTP 204; rovnako t4, t4b, t4c
```

## Triggery a reštart

**T6: časový trigger beží raz, aj po reštarte.** A vypni.

```bash
AT=$(date -u -v+2M +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -d '+2 min' +%Y-%m-%dT%H:%M:%SZ)
approve() { jq -n --arg id "$1" --argjson rev "$2" --argjson trig "$3" --arg a "$A" --argjson val "$4" '{
  schema_version:"1.0", kind:"rule_plan", household_id:"pilot-home", plan_id:$id, revision:$rev,
  actor:{actor_type:"user",actor_id:"pilot-owner"}, trigger:$trig, conditions:[],
  steps:[{step_id:"step:a",device_id:$a,capability_id:"power",operation:"set",value:$val,depends_on:[],
          required_role:"owner",requires_confirmation:false,on_failure:"stop"}]}' \
  | g v1/plans/approve -X POST -d @-; }

approve plan:test-503-cas 1 "{\"type\":\"at\",\"at\":\"$AT\"}" true    # HTTP 201
approve plan:test-503-cas 1 "{\"type\":\"at\",\"at\":\"$AT\"}" false   # HTTP 409: schválenú revíziu nemožno zmeniť
```

Do 35 s po čase `$AT` sa A zapne. Potom over výsledok:

```bash
g v1/rule-fires                    # jeden výskyt plan:test-503-cas
g 'v1/commands?limit=3'            # request.actor = automation, actor_id = fire:…
g v1/plans/runs/fire:SEM_DOPLN     # state: completed, revision: 1
```

Teraz A **ručne vypni** a reštartuj Genesis app (*Doplnky → OS Genesis Pilot → Reštartovať*). Po minúte musí platiť:

- A ostane vypnuté,
- `v1/rule-fires` má stále jeden výskyt,
- `v1/commands` nemá nový povel.

**T7: stavový trigger.** A aj B vypni. Potom:

```bash
approve plan:test-503-stav 1 "{\"type\":\"device_state\",\"device_id\":\"$B\",\"capability_id\":\"power\",\"value\":true}" true
```

Zapni B v HA aplikácii a A sa zapne do ~5 s, len raz. Ďalšie zapnutie B je nový výskyt a A sa zapne znova. Je to očakávané.

**Vypnutie stavového triggera po teste.** Endpoint na zrušenie triggera zatiaľ neexistuje. Schváľ preto novšiu revíziu s časom v minulosti. Výskyt sa zaznamená ako oneskorený (`missed_window`), nič sa nespustí a ďalšie zapnutie B už nič neurobí:

```bash
approve plan:test-503-stav 2 '{"type":"at","at":"2026-01-01T00:00:00Z"}' true
```

## Čo poslať do Jiry

- súbory `run:t1.json` až `run:t5.json`,
- výstupy `v1/rule-fires`, `v1/commands?limit=20` a `v1/plans/runs/…` z T6,
- verziu app a HA,
- poznámku, čo sa fyzicky dialo so svetlami.

Tokeny ani cookie `ingress_session` do Jiry nedávaj. Ak sa výsledok líši od tabuľky, pošli presný výstup daného testu.

Testovacie prepínače z kroku 0 potom môžeš z `configuration.yaml` zmazať.
