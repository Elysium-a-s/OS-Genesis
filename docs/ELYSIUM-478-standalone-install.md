# ELYSIUM-478 — samostatná Linux jednotka

Prvý stavebný krok inštalátora je `standalone/verify-image.sh VERSION`. Vyžaduje
Docker s Buildx, `jq` a Cosign. Zo značky verzie načíta digest, overí Sigstore
keyless podpis s identitou vydávacieho workflow na `main` a stiahne len
overený digest. Na štandardný výstup vráti `image@sha256:…`; inštalátor smie
spustiť iba tento výsledný odkaz. Neplatný alebo chýbajúci podpis skončí
chybou ešte pred stiahnutím obrazu. Existujúca verzia `0.1.9` môže byť
nepodpísaná; použiť treba až novú verziu vydanú po ELYSIUM-483.

Tento krok **nie je inštalátor ani aktualizátor**. Zatiaľ nevyberá architektúru,
nezakladá služby, nerobí prvé párovanie a neprepína kandidáta ani nevracia
staršiu verziu. Cieľový mini PC a architektúru treba zvoliť podľa pilotnej
matice ELYSIUM-488. Až potom možno zostaviť jeho obraz a bezpečný postup
prvého štartu, výmeny verzie a rollbacku. HA Green zostáva nedotknutý.
