# ELYSIUM-488 — výber fyzického pilotu

**Stav:** pracovná matica. Presné modely, jazyk a prahy sa musia schváliť pred prvým fyzickým behom. Neznáme údaje nie sú výsledkami testu.

## Zariadenia a zdroj pravdy

| Rola v pilote | Kandidát a cesta | Presný model / firmvér | Zdroj pravdy | Sieť a závislosti | Bezpečnostná trieda |
| --- | --- | --- | --- | --- | --- |
| Jednoduchý povel | HA zariadenie „Kitchen“, Tuya „Smart Bulb“, Smart Life → Tuya → HA → Genesis | HA uvádza iba „Smart Bulb“; presný model a firmvér zistiť zo štítku a aplikácie | Fyzické svetlo + čerstvá HA entita | Wi‑Fi, internet a cloud Tuya; **nie** lokálny adaptér | Nízka; iba zapnutie/vypnutie |
| Senzor | HA zariadenie „Kupelka vlhkost a teplota“, Tuya | HA uvádza iba „Temperature and Humidity Sensor“; presný model a firmvér neznámy | Fyzický podnet + čas zmeny teploty a vlhkosti | Cesta Tuya; miestny protokol a cloudovú závislosť ešte overiť | Nízka; iba čítanie |
| Zložitejší stav | HA zariadenie „LG TV“ cez HomeKit Device | HA uvádza **LG OLED55C12LA**; firmvér zistiť z TV | Obrazovka a zvolený vstup + čerstvý stav v HA | Lokálna HomeKit cesta podľa HA integrácie; overiť pri vypnutom internete | Nízka pre stav a vstup; žiadne bezpečnostné akcie |

Pre každý riadok pred testom doplniť entity ID len do **lokálneho** záznamu. Do Gitu/Jiry neposielať tokeny, sériové čísla ani súkromné údaje. Tuya cloud sa za natívny lokálny protokol nepovažuje.

**Prvý lokálny protokol bol vybraný 2026-12-07:** Shelly Gen2+ cez JSON-RPC v lokálnej sieti, bez HA a cloudu (ELYSIUM-476). Adaptér a časové pravidlá (ELYSIUM-479) prešli automatickými testami s falošným zariadením. Presný model Shelly v domácnosti ešte nie je určený ani fyzicky overený; tento kandidát nenahrádza žiadny z troch riadkov vyššie bez rozhodnutia pred pilotom.

**Pozorovanie 2026-12-07:** tieto tri kandidátske zariadenia a ich názvy/modelové polia boli viditeľné v HA inventári. To potvrdzuje evidenciu v HA, nie fyzickú dostupnosť, funkčný povel, firmvér ani natívnu podporu Genesis. Pri senzore HA zobrazil teplotu a vlhkosť; funkčnosť čerstvého readbacku sa ešte netestovala.

## Scenáre

| Scenár | Akcia a očakávaný dôkaz |
| --- | --- |
| Povel a čerstvé potvrdenie | Zapnúť a vypnúť pilotné svetlo; uložiť povel, odpoveď poskytovateľa, čas a fyzicky pozorovaný stav oddelene. Odpoveď poskytovateľa sama osebe nesmie znamenať `device_confirmed`. |
| Senzor a zložitejší stav | Vyvolať fyzickú zmenu, overiť atribúty a čas aktualizácie; starý alebo nedostupný stav má byť `unknown`. |
| Behavior 1: unlock → relock | Použiť iba bezpečné testovacie zariadenie. Skontrolovať autorizáciu, vykonanie, relock a incident pri nepotvrdení. |
| Behavior 2: zrušenie cieľa/režimu | Spustiť teardown s rovnakou identitou požiadavky; pravidlo zmazať iba po potvrdenom `withdrawn` alebo `nothing_to_withdraw`. |
| Dve roly | Vlastník schváli a vidí audit; druhá rola vykoná iba výslovne povolenú akciu. Odmietnutie nesmie odhaliť cudzie údaje. |
| Výpadok | Zopakovať povel bez internetu a bez HA. HA zariadenie musí ukázať nedostupnosť hubu zvlášť od posledného stavu; lokálnu Shelly cestu overiť fyzicky podľa ELYSIUM-476/479. |

Podrobný postup pre retry, kompenzáciu a triggery je v [ELYSIUM-503-overenie.md](ELYSIUM-503-overenie.md). Inventár HA Green a jeho neoverené údaje sú v [ELYSIUM-332-pilot-hardware.md](ELYSIUM-332-pilot-hardware.md).

## Meranie a stop brány

Pred behom zapísať verziu HA, Genesis app, firmvér, topológiu siete, voľnú RAM/úložisko a časovú synchronizáciu. Pri každej akcii zaznamenať čas povelu, provider odpovede, čerstvého stavu a fyzického pozorovania; úspech, odmietnutie a neznámy výsledok vyhodnotiť oddelene. Zaznamenať aj počet nesprávnych úspechov, neautorizovaných vykonaní, chýbajúcich relockov a stratených auditných udalostí.

**Bezpodmienečná stop brána:** akýkoľvek falošný `device_confirmed`, neautorizované vykonanie, nepotvrdený relock bez viditeľného incidentu alebo strata auditnej stopy. Pilot sa potom zastaví, incident sa zachová a príčina sa opraví pred ďalším rozšírením. Číselné limity odozvy, dostupnosti a záťaže treba určiť z východiskového merania na konkrétnom hardvéri pred testom, nie spätne podľa výsledku.

## Rozhodnutia pred schválením

- Presné tri modely a firmvér vrátane senzora a zložitejšieho zariadenia.
- Druhá testovacia rola, dva konkrétne bezpečné Behavior scenáre a jazyk hlasu.
- Samostatný Genesis mini PC alebo iba HA Green pre túto fázu; dostupné rádiá a presný model Shelly pre zvolený lokálny protokol.
- Číselné prahy odozvy, dostupnosti, RAM/CPU a počtu opakovaní po východiskovom meraní.

Tento dokument pripravuje výber; nie je schválením pilotu ani dôkazom fyzického PASS.
