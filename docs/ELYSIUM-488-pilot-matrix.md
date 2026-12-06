# ELYSIUM-488 — výber fyzického pilotu

**Stav:** pracovná matica. Presné modely, jazyk a prahy sa musia schváliť pred prvým fyzickým behom. Neznáme údaje nie sú výsledkami testu.

## Zariadenia a zdroj pravdy

| Rola v pilote | Kandidát a cesta | Presný model / firmvér | Zdroj pravdy | Sieť a závislosti | Bezpečnostná trieda |
| --- | --- | --- | --- | --- | --- |
| Jednoduchý povel | Jedna existujúca „Smart Bulb“, Smart Life → Tuya → HA → Genesis | Zistiť zo štítku a aplikácie | Fyzické svetlo + čerstvá HA entita | Wi‑Fi, internet a cloud Tuya; **nie** lokálny adaptér | Nízka; iba zapnutie/vypnutie |
| Senzor | Vybrať konkrétny senzor s čerstvým stavom v HA | Vybrať model a firmvér | Fyzický podnet + čas zmeny entity | Zapísať protokol, hub a cloudovú závislosť | Podľa použitia; bezpečnostný senzor len na čítanie |
| Zložitejší stav | Vybrať zariadenie s aspoň dvoma stavmi alebo atribútmi | Vybrať model a firmvér | Stav na zariadení + nezávislé čítanie | Zapísať protokol, hub a cloudovú závislosť | Bez zámkov, brán, kotlov a iných rizikových akcií |

Pre každý riadok pred testom doplniť entity ID len do **lokálneho** záznamu. Do Gitu/Jiry neposielať tokeny, sériové čísla ani súkromné údaje. Lokálny protokol pre ELYSIUM-476 vybrať až podľa skutočného modelu a jeho podpory; Tuya cloud sa za natívny lokálny protokol nepovažuje.

## Scenáre

| Scenár | Akcia a očakávaný dôkaz |
| --- | --- |
| Povel a čerstvé potvrdenie | Zapnúť a vypnúť pilotné svetlo; uložiť povel, odpoveď poskytovateľa, čas a fyzicky pozorovaný stav oddelene. Odpoveď poskytovateľa sama osebe nesmie znamenať `device_confirmed`. |
| Senzor a zložitejší stav | Vyvolať fyzickú zmenu, overiť atribúty a čas aktualizácie; starý alebo nedostupný stav má byť `unknown`. |
| Behavior 1: unlock → relock | Použiť iba bezpečné testovacie zariadenie. Skontrolovať autorizáciu, vykonanie, relock a incident pri nepotvrdení. |
| Behavior 2: zrušenie cieľa/režimu | Spustiť teardown s rovnakou identitou požiadavky; pravidlo zmazať iba po potvrdenom `withdrawn` alebo `nothing_to_withdraw`. |
| Dve roly | Vlastník schváli a vidí audit; druhá rola vykoná iba výslovne povolenú akciu. Odmietnutie nesmie odhaliť cudzie údaje. |
| Výpadok | Zopakovať povel bez internetu a bez HA. HA zariadenie musí ukázať nedostupnosť hubu zvlášť od posledného stavu; lokálna cesta sa hodnotí až po ELYSIUM-476. |

Podrobný postup pre retry, kompenzáciu a triggery je v [ELYSIUM-503-overenie.md](ELYSIUM-503-overenie.md). Inventár HA Green a jeho neoverené údaje sú v [ELYSIUM-332-pilot-hardware.md](ELYSIUM-332-pilot-hardware.md).

## Meranie a stop brány

Pred behom zapísať verziu HA, Genesis app, firmvér, topológiu siete, voľnú RAM/úložisko a časovú synchronizáciu. Pri každej akcii zaznamenať čas povelu, provider odpovede, čerstvého stavu a fyzického pozorovania; úspech, odmietnutie a neznámy výsledok vyhodnotiť oddelene. Zaznamenať aj počet nesprávnych úspechov, neautorizovaných vykonaní, chýbajúcich relockov a stratených auditných udalostí.

**Bezpodmienečná stop brána:** akýkoľvek falošný `device_confirmed`, neautorizované vykonanie, nepotvrdený relock bez viditeľného incidentu alebo strata auditnej stopy. Pilot sa potom zastaví, incident sa zachová a príčina sa opraví pred ďalším rozšírením. Číselné limity odozvy, dostupnosti a záťaže treba určiť z východiskového merania na konkrétnom hardvéri pred testom, nie spätne podľa výsledku.

## Rozhodnutia pred schválením

- Presné tri modely a firmvér vrátane senzora a zložitejšieho zariadenia.
- Druhá testovacia rola, dva konkrétne bezpečné Behavior scenáre a jazyk hlasu.
- Samostatný Genesis mini PC alebo iba HA Green pre túto fázu; dostupné rádiá a prvý lokálny protokol.
- Číselné prahy odozvy, dostupnosti, RAM/CPU a počtu opakovaní po východiskovom meraní.

Tento dokument pripravuje výber; nie je schválením pilotu ani dôkazom fyzického PASS.
