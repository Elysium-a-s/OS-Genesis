# ELYSIUM-476: prvý natívny lokálny adaptér, Shelly

Prvý adaptér, ktorý ovláda zariadenie bez Home Assistanta. Ide o Shelly Gen2 a novšie (Plus, Pro, Gen3) cez ich lokálne RPC v domácej sieti, bez cloudu Shelly. Vlastník ho vybral 7. 12. 2026. Matica ELYSIUM-488 protokol nechávala otvorený.

**Overené je to iba proti falošnému zariadeniu v testoch, ktoré hovorí podľa verejnej dokumentácie Shelly Gen2 API. Na skutočnom zariadení to zatiaľ nebežalo.** Postup fyzického overenia je nižšie.

## Čo adaptér robí

Shelly Gen2+ vystavuje JSON-RPC 2.0 na `ws://<adresa>/rpc`. Adaptér cez to isté rozhranie páruje, číta stav, prijíma udalosti aj posiela povely.

### Párovanie

`GET /v1/adapters/shelly/discovery` (iba vlastník) počas piatich sekúnd
vyhľadáva mDNS službu `_shelly._tcp.local.`. Vráti najviac 64 návrhov
`{"host":"192.168.1.40","service":"…"}`. Výsledok iba navrhne adresu;
nie je dôkazom modelu ani podpory a nič nespáruje. Vlastník zvolený `host`
pošle do existujúceho párovacieho endpointu, ktorý zariadenie preverí cez RPC.
Ak mDNS nie je dostupné, endpoint vráti 503 `shelly_discovery_unavailable`.
Prázdne pole znamená iba to, že počas okna neprišla odpoveď.

HA app zatiaľ používa izolovanú sieť bez `host_network`. Multicast mDNS z nej
nemusí vidieť LAN zariadenia; túto zmenu sieťového režimu treba posúdiť pred
zapnutím v pilotnom obraze. Adresa z routera alebo aplikácie Shelly ostáva
funkčnou cestou prvého párovania.

`POST /v1/adapters/shelly/devices` (iba vlastník) s `{"host": "192.168.1.40"}`:

1. Adresa musí byť v lokálnej sieti: súkromná alebo link-local IP adresa, meno `.local` alebo meno bez domény, voliteľne s portom. Genesis cez párovanie nesiahne na stroj na internete (422 `invalid_host`).
2. Genesis prečíta `Shelly.GetDeviceInfo` a `Shelly.GetStatus`. Nič na zariadení nemení.
3. Zariadenie sa spáruje, iba keď platí všetko:
   - je Gen2 alebo novšie,
   - nemá zapnuté heslo,
   - má aspoň jeden výstup `switch:<n>`.

   Inak Genesis odpovie 409 `shelly_auth_required` alebo 422 `shelly_unsupported` (`generation_1`, `no_switch_output`). Nedostupné zariadenie je 503 `shelly_unreachable`.
4. Každý výstup sa stane zariadením Genesis `shelly:<id zariadenia>:switch:<n>` so schopnosťou `power`. Identita je trvalé `id` zariadenia, nie adresa. Nové párovanie z inej adresy, napríklad po zmene DHCP, adresu iba aktualizuje.

`GET /v1/adapters/shelly/devices` vypíše spárované zariadenia, ich výstupy a zdravie spojenia. `DELETE /v1/adapters/shelly/devices/{id}` zariadenie zabudne a odoberie jeho výstupy z inventára. Povely a ich audit v ledgeri ostanú.

### Stav a udalosti

Ku každému spárovanému zariadeniu drží Genesis jedno trvalé spojenie:
- po pripojení prečíta celý stav (`DeviceSnapshot`),
- zariadenie potom samo posiela `NotifyStatus` pri každej zmene, napríklad po stlačení tlačidla (`DeviceEvent`),
- každých 30 sekúnd sa Genesis spýta na celý stav. Keď do 5 sekúnd neodpovie, spojenie sa berie ako stratené.

**Bez spojenia nie je stav posledný známy.** Výstupy sú `offline` s neznámou hodnotou, kým sa spojenie neobnoví. Pokusy o spojenie idú po 1, 2, 4 až 30 sekundách. `health` ukazuje `connected`, `last_seen_at`, `last_error` a `reconnects`.

Výpadok HA sa týka iba zariadení z HA a výpadok Shelly iba Shelly. Inventár drží oba zdroje vedľa seba.

### Povel a jeho potvrdenie

Povel ide cez `POST /v1/commands` rovnako ako na zariadenie z HA. Platia rovnaké pravidlá ako pri HA: ledger, idempotencia aj audit. **Funguje aj bez nastaveného HA.** Povel na iné zariadenie než Shelly bez HA ostáva 503 ako doteraz.

| Čo sa stalo | Stav povelu |
| --- | --- |
| spojenie so zariadením sa nepodarilo, nič neodišlo | `failed`, `device_unreachable` |
| zariadenie `Switch.Set` odmietlo chybou RPC | `failed`, `provider_rejected` |
| zariadenie na `Switch.Set` odpovedalo | `provider_confirmed` (dôkaz `ProviderAck`) |
| nové čítanie `Switch.GetStatus` má požadovanú hodnotu **a** zdroj `WS_in` | `device_confirmed` (dôkaz `DeviceObservation`) |
| nové čítanie má inú hodnotu alebo iný zdroj, napríklad `button` | `unknown`, `result_unverified` |
| odpoveď nepríde do 8 sekúnd | `unknown`, `result_unverified` |

**Prečo zdroj `WS_in`.** Rovnaká hodnota po povele ešte nedokazuje, že ju nastavil tento povel. Mohol ju nastaviť niekto tlačidlom. Shelly pri každom výstupe hovorí, čo ho zmenilo naposledy. Iba `WS_in` (povel cez RPC) a požadovaná hodnota spolu znamenajú potvrdenie zariadením. Nesprávny alebo nedokázaný výsledok je `unknown`, nie úspech.

## Čo zatiaľ nie je

- **Heslo zariadenia.** Zariadenie so zapnutou autentifikáciou sa nespáruje. Genesis by musel heslo uložiť a overovať sa digestom SHA-256. To je samostatné rozhodnutie o ukladaní tajomstva.
- **mDNS v HA app.** Core má vyhľadávací endpoint, ale izolovaná sieť app nemusí prepustiť multicast; `host_network` sa v tomto kroku nezapína.
- **Meranie spotreby.** Shelly PM posiela `apower` a `aenergy`, ale tento krok ich ešte nezapisuje do merania ELYSIUM-497.
- **Energetický plán, hlas a dočasné prístupy (Behavior)** na zariadení Shelly zatiaľ vyžadujú nastavené HA. Jednorazové časové pravidlá a ručné plány už používajú Shelly bez HA (ELYSIUM-479). Stavový trigger Shelly ešte nie je implementovaný; fyzický výpadok HA treba overiť na pilotnom zariadení.
- **Výstupy iné ako `switch`** (žiarovky `light`, rolety `cover`) sa nepárujú.

## Fyzické overenie (asi 20 minút)

Potrebné je zariadenie Shelly Gen2+ s výstupom, napríklad Plus 1PM alebo Plus Plug S, v rovnakej sieti ako jednotka, a vypnuté heslo v jeho webovom rozhraní.

1. **Adresa.** V aplikácii Shelly alebo v routeri zistite IP adresu zariadenia.
2. **Párovanie.** `g` je funkcia z kroku 1 v [ELYSIUM-503](ELYSIUM-503-overenie.md):

   ```bash
   g v1/adapters/shelly/devices -X POST -H 'Content-Type: application/json' -d '{"host":"192.168.1.40"}' | jq '{shelly_id, model, app, generation, device_ids, health}'
   ```

3. **Povel bez HA.** Zastavte integráciu HA alebo odpojte HA app od HA. Potom:

   ```bash
   g v1/commands -X POST -H 'Content-Type: application/json' \
     -d '{"household_id":"<household>","device_id":"<device_id z kroku 2>","value":true,"idempotency_key":"shelly-1","correlation_id":"shelly-1"}' | jq '{status, reason, evidence}'
   ```

   Očakávané: relé cvakne a `status` je `device_confirmed`.
4. **Udalosť.** Stlačte tlačidlo na zariadení a skontrolujte `g v1/devices`: výstup má novú hodnotu so `state_source` `device_event`.
5. **Výpadok.** Odpojte zariadenie od napájania. Do 35 sekúnd je výstup `offline` a povel naň vráti 409. Po zapnutí sa spojenie obnoví samo.

Do Jiry patrí model a firmvér, výstupy krokov 2 až 5 a čas obnovy z kroku 5. Tokeny ani adresy domácnosti do Jiry nedávajte.

## Kde je kód

- [core/src/shelly.rs](../core/src/shelly.rs): párovanie, spojenie, povel a falošné zariadenie v testoch.
- [core/src/ha_command.rs](../core/src/ha_command.rs): `run_power_command` posiela povel podľa poskytovateľa zariadenia. O ceste rozhodne ešte pred prijatím do ledgeru, takže povel, ktorý sa nemá ako odoslať, sa ani neprijme.
