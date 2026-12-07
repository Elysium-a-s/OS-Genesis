# Shelly adaptér

Prvý natívny lokálny adaptér (ELYSIUM-476): Shelly Gen2 a novšie cez lokálne JSON-RPC na `ws://<adresa>/rpc`, bez Home Assistanta a bez cloudu. Implementácia je v [core/src/shelly.rs](../../core/src/shelly.rs). mDNS návrhy, párovanie, stav, udalosti, povel s potvrdením a fyzické overenie sú opísané v [docs/ELYSIUM-476-shelly.md](../../docs/ELYSIUM-476-shelly.md).
