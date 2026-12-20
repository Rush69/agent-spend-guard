# IntentLock — how to run

```bash
rustup target add wasm32v1-none
cargo test                                            # 30 tests
cargo build --target wasm32v1-none --release -p spend-guard
npm install
node scripts/deploy-testnet.mjs                       # recorded TOCTOU proof sequence
node scripts/deploy-wallet-proof.mjs <G... address>   # fresh owner=agent=wallet contract, seeded Draft intent
```

- Contract: `contracts/spend-guard/src/lib.rs` (Soroban, policy-version binding)
- Evidence: `evidence-testnet.json` (TOCTOU proof), `evidence-wallet-proof.json` (fresh wallet contract)
- UI: `docs/index.html` — read-only proof default, desktop wallet signing, badged simulation
- Testnet only. Never put real keys in this repo; deploy script reads
  throwaway identities from `stellar keys` local storage.
