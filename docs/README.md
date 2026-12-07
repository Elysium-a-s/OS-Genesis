# Dokumentácia

Sem patria potvrdené rozhodnutia architektúry, postup nasadenia, prevádzka a diagnostika. Koncepčné podklady sú zatiaľ v priečinku [OS Genesis v Confluence](https://sarockylukas.atlassian.net/wiki/spaces/Elysium/folder/46891009/OS+Genesis). Rozhodnutia z pilotu sa sem prenesú s dátumom a dôkazom.

## Pilotný hardvér

- [ELYSIUM-332 — inventár Home Assistant Green](ELYSIUM-332-pilot-hardware.md): potvrdené parametre modelu, otvorené údaje konkrétnej jednotky a brána dokončenia.

## Bezpečnosť

- [ELYSIUM-347 — párovanie, roly a správa tajomstiev](ELYSIUM-347-identita.md): čomu má návrh zabrániť, ako to rieši, a čo zostáva otvorené.

## Prevádzka

- [ELYSIUM-348 — záloha, aktualizácia a obnova](ELYSIUM-348-obnova.md): postup pre prevádzkovateľa, čo Genesis po reštarte urobí sám, a čo nie je odmerané.
- [ELYSIUM-352 — inštalácia, aktualizácia a rollback HA app](ELYSIUM-352-instalacia.md): zvolená distribučná cesta, prečo Supervisor novú verziu nevidí hneď, a prečo rollback potrebuje zálohu spravenú pred aktualizáciou.
- [ELYSIUM-481 — migrácia z Home Assistanta](ELYSIUM-481-migracia.md): náhľad, ktorý nič nemení, a presun automatizácií potvrdený odtlačkom s návratom. Čo Genesis z HA vie ovládať, duplicitné koncové body, ktoré automatizácie sa dajú presne preložiť, a v akom poradí sa pri presune a návrate zapína a vypína.
- [ELYSIUM-497 — energetický plán](ELYSIUM-497-energia.md): meranie spotreby a jeho neistota, tarifa a náhľad plánu, schválenie, denné vykonanie cez ledger povelov a vyhodnotenie úspory pred schválením a po ňom.
- [ELYSIUM-483 — aktualizácia, návrat a obnova identity](ELYSIUM-483-aktualizacia.md): snímok pred migráciou, hranica návratu, obnova poškodenej databázy s bezpečným novým párovaním, audit vydaní a čo z podpisu balíka ešte chýba.

## Protokoly

- [ELYSIUM-476 — prvý natívny lokálny adaptér, Shelly](ELYSIUM-476-shelly.md): Shelly Gen2+ cez lokálne RPC bez HA a bez cloudu. Párovanie podľa adresy, stav a udalosti, povel potvrdený zariadením len s jeho vlastným zdrojom, čo zatiaľ nie je, a fyzické overenie.
- [ELYSIUM-349 — Matter a Thread na pilotnom hardvéri](ELYSIUM-349-matter-thread.md): rádiový hardvér Green, čo z Matteru funguje už dnes cez Home Assistant, možnosti SDK, a rozhodnutie odložiť natívnu implementáciu. Podpora nie je deklarovaná — fyzický test je rozpísaný, ale neprebehol.
