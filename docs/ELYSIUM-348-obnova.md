# ELYSIUM-348 — záloha, aktualizácia a obnova

Postup pre prevádzkovateľa a to, čo Genesis pre obnovu robí sám. Čo z toho ešte nie je odmerané, je vymenované na konci.

## Čo je stav

Celý stav Genesis je **jeden SQLite súbor** — v Home Assistant app `/data/genesis-ledger.sqlite3`, inak podľa `GENESIS_LEDGER_PATH`. Obsahuje:

| Obsah | Prečo ho nemožno stratiť |
| --- | --- |
| Povely a ich auditné udalosti | Jediný pravdivý záznam o tom, čo sa poslalo na zariadenia |
| Časovo obmedzené granty a incidenty | Otvorený prístup, ktorý treba vrátiť späť |
| Hlasové záznamy a audit | Doklad o tom, čo asistent rozhodol a prečo |
| Vydané kreditívy | Kto má prístup; ich strata znamená nové párovanie pre všetkých |
| Triggery pravidiel a ich výskyty | Po obnove sa jednorazový časový trigger nesmie zaznamenať druhýkrát |
| Behy plánov a rezervované kroky | Prerušený beh sa nesmie automaticky odoslať druhýkrát |
| História externých HA zmien | Podklad na opakovateľnú simuláciu pravidiel a konfliktov |

Konfigurácia (tokeny, HA adresa) v súbore nie je — tá žije v prostredí, respektíve v možnostiach app. Záloha databázy teda **neobsahuje** bootstrap tokeny ani HA token.

## Záloha

`POST /v1/backup` s owner tokenom vypíše konzistentnú kópiu do `GENESIS_BACKUP_DIR` a vráti cestu a veľkosť. Meno nesie čas vzniku; existujúci súbor sa neprepíše.

Kópia vzniká cez SQLite `VACUUM INTO`, teda pod čítacou transakciou. **`cp` za behu nie je záloha**: môže skončiť v strede zápisu a dať poškodený súbor. Ak služba beží, používajte endpoint; ak je zastavená, obyčajná kópia súboru stačí.

Záloha je plnohodnotná databáza — dá sa otvoriť a prečítať bez obnovy, čo je najrýchlejší spôsob, ako si ju overiť. Test v `core/src/backup.rs` presne to robí.

## Obnova

Obnovu robí prevádzkovateľ pri **zastavenej službe**. Genesis ju úmyselne nevie spustiť sám: podsunúť si súbor pod otvoreným spojením je cesta k poškodeniu.

1. Zastaviť app alebo službu.
2. Odložiť si súčasný `genesis-ledger.sqlite3` (aj keď sa zdá pokazený — je to dôkazový materiál).
3. Nakopírovať zálohu na jeho miesto a odstrániť prípadné pomocné súbory (`-journal`, `-wal`, `-shm`), aby k novému súboru nezostal starý žurnál.
4. Spustiť službu a skontrolovať log: `Genesis core listening`, a pri otvorených akciách `timed access resumed after a restart` alebo `command adopted as unknown after a restart`.
5. Overiť `GET /health`, potom `GET /v1/devices` a `GET /v1/access`.

Po obnove staršej zálohy platí, že sa vrátil aj stav prístupov: kreditívy vydané po zálohe neexistujú a ich držitelia sa musia spárovať znova.

## Aktualizácia

Schéma sa rozširuje prírastkovo (`CREATE TABLE IF NOT EXISTS`, ohraničené `ALTER`), takže nová verzia si databázu doplní pri otvorení sama. Aktívne pravidlá, granty ani kreditívy sa pri tom nemažú — žiadna migrácia riadky neodstraňuje.

Databáza si pamätá verziu schémy v `PRAGMA user_version`. Pred aktualizáciou si urobte zálohu; nie preto, že by migrácia mazala, ale preto, že rollback bez zálohy je neúplný (nižšie).

Schéma v2 pridáva triggery a ich trvalé výskyty. Starší core so schémou v1 ju zámerne odmietne otvoriť; rollback vyžaduje zálohu pred aktualizáciou.

Schéma v3 pridáva behy plánov a ich rezervované kroky. Prerušený beh sa po štarte označí `unknown`; opakovanie rovnakého `run_id` vráti pôvodný záznam bez ďalšieho povelu.

Schéma v4 pridáva históriu externých HA zmien pre simulátor. Staré udalosti sa spätne nedopĺňajú; rollback na v3 vyžaduje zálohu pred aktualizáciou.

Schéma v5 pridáva nastavenie proaktívnych návrhov pre prehľad upozornení. Rollback na v4 vyžaduje zálohu pred aktualizáciou.

Schéma v6 pridáva krátky kontext hlasovej relácie. Ukladá iba domácnosť, aktéra, reláciu, miestnosť a expiráciu; rollback na v5 vyžaduje zálohu pred aktualizáciou.

Schéma v7 pridáva oddelenú schválenú hlasovú pamäť a lokálne nastavenie detského profilu. Rollback na v6 vyžaduje zálohu pred aktualizáciou.

Schéma v8 pridáva trvalé záznamy o vydaných proaktívnych návrhoch pre 24-hodinový limit. Rollback na v7 vyžaduje zálohu pred aktualizáciou.

Schéma v9 pridáva hosťovské oprávnenia na vybrané zariadenia a audit ich zmien a odmietnutí. Rollback na v8 vyžaduje zálohu pred aktualizáciou.

Schéma v14 pridáva vzorky spotreby, tarifu a schválený energetický plán s jeho prechodmi (ELYSIUM-497). Hranica návratu ostáva 13: binár so schémou 13 databázu prevezme a tieto tabuľky zahodí. Plán sa tým zastaví a zariadenia ostanú v stave po poslednom prechode. Plán nikdy neriadi citlivé zariadenia, takže nič bezpečnostné sa nestratí. V14 nesie aj záznamy presunov automatizácií z HA (ELYSIUM-481). Starší binár ich zahodí, ale pravidlá v Genesis aj vypnuté automatizácie v HA ostanú. Záloha staršia než presun o ňom nevie, preto po jej obnove treba skontrolovať v HA vypnuté automatizácie, ako opisuje [ELYSIUM-481](ELYSIUM-481-migracia.md). V14 nesie aj spárované zariadenia Shelly (ELYSIUM-476). Starší binár ich zahodí a ich výstupy zmiznú z inventára, kým sa znova nespárujú. Povely a audit ostanú.

Schéma v13 pridáva audit vydaní a hranicu návratu (ELYSIUM-483). Od nej si core pred každou migráciou sám urobí snímok do priečinka záloh a bez neho migráciu nespustí. Podrobnosti sú v [ELYSIUM-483](ELYSIUM-483-aktualizacia.md).

## Rollback

Staršia verzia **odmietne otvoriť novšiu databázu** a skončí chybou `the database was written by a newer Genesis`. Je to zámer: keby sa spustila, pracovala by s obsahom, o ktorom nevie, a to je presne spôsob, ako sa stratia aktívne pravidlá — tichým prepísaním alebo ignorovaním.

Rollback preto znamená: zastaviť službu, obnoviť zálohu spravenú **pred** aktualizáciou, a spustiť staršiu verziu. Bez tej zálohy sa rollback nedá urobiť bezpečne.

Od schémy 13 (ELYSIUM-483) to platí iba pre návrat cez hranicu, ktorú novšia verzia nepovolila. Keď ju povolí (`downgrade_floor`), starší binár novšiu databázu prevezme sám a novšiu odloží ako dôkaz. Zálohu pred aktualizáciou si core od schémy 13 robí sám. Obnovu poškodenej databázy vie spraviť pri štarte cez `GENESIS_RESTORE_BACKUP`; ručný postup vyššie ostáva pre verzie bez tejto voľby.

Zábrana platí od schémy verzie 1 dopredu. Databázu, ktorá vznikla pred jej zavedením, má nulu a staršie verzie ju otvoria — pre tento jeden krok naspäť zábrana neplatí.

## Otvorené povely po reštarte

Po štarte nie je nič na ceste: povel, ktorý zostal v `accepted` alebo `sent`, už výsledok nedostane. Genesis to prizná, nedopoviedava:

1. `grant::resume` prevezme povely časovo obmedzených grantov — prizná ich ako `unknown`, založí incident `result_lost` a grant radšej považuje za otvorený, než by ho nechal bez zámku.
2. `Ledger::adopt_interrupted` doberie ostatné, teda povely z panela a z hlasu, a prizná ich ako `unknown` s dôvodom `interrupted_before_result`.

Poradie nie je ľubovoľné: keby druhý krok bežal prvý, grant by našiel povel už uzavretý a incident by nevznikol.

Žiadny z týchto povelov sa nevydáva za vykonaný. `unknown` znamená „stav zariadenia je neistý" a zosúladenie (ELYSIUM-344) ho dorovná pozorovaním alebo ďalším pokusom.

## Čo nie je odmerané

**Čas návratu.** Toto je pilotné meranie a v CI ho urobiť nemožno; potrebuje skutočný Home Assistant Green. Merať treba od zastavenia app po tri body: `GET /health` vráti 200, `GET /v1/devices` vráti aspoň jedno zariadenie (teda HA sedenie je znova nadviazané), a `GET /v1/access` nehlási nič, čo malo byť zosúladené a nebolo. Bez toho je akékoľvek číslo o čase návratu iba odhad.

**Obnova na hardvéri.** Postup vyššie je overený logicky a v testoch (záloha sa dá otvoriť, staršia verzia novšiu databázu odmietne, prerušené povely sa preberú). Na Home Assistant Green, po skutočnom výpadku napájania a s reálnym zariadením, overený nie je — patrí to k ELYSIUM-350.

**Automatická záloha.** Endpoint zálohu vytvorí, ale nikto ho sám nevolá: žiadny plán, žiadna rotácia, žiadne mazanie starých. Kým to nebude, záloha je úkon prevádzkovateľa alebo vec záloh Home Assistanta.
