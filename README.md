# AgentSpendGuard

Exact-approval payment guardrail for AI agents on Stellar (Soroban).

An AI agent should never be able to move money on a vague "looks good".
AgentSpendGuard escrows XLM in a Soroban contract and enforces:

1. **Draft first** — the agent only *proposes* a payment intent
   (`propose` -> status `Draft`, NOT PAID). Proposing moves no funds.
2. **Exact human approval** — the owner approves one exact intent id
   (`approve`). There is no blanket or vague approval.
3. **Execute once** — the agent executes that approved intent exactly once
   (`execute`). Replay is rejected on-chain.
4. **Policy re-checked at execution** — per-transaction cap, daily cap,
   recipient allowlist, expiry ledger, and pause switch are enforced both
   at proposal and again at execution time.
5. **Revoke / pause** — the owner can revoke a pending intent or pause
   the whole guard at any time.

## Testnet proof (20 Dec 2026)

- Contract: `CCLQKD63JIBG2WUHHYQTHLSFLHK5JMGRPOS6NTE6OBOM7THVMUYZ7HDR`
- Execute tx: `ea4c42353bdd8c853f99acb37e7357627826f7cfd3621d76321f70d47f431d7e`
  (0.5 XLM escrow -> allowlisted recipient; recipient balance
  10000 -> 10000.5 testnet XLM)
- Execute-before-approve rejected: contract error #11 (`IntentNotApproved`)
- Replay rejected: contract error #12 (`AlreadyExecuted`)
- Full evidence: `evidence-testnet.json`

## Run

```bash
# Rust + wasm target
rustup target add wasm32v1-none
cargo test
stellar contract build

# Throwaway TESTNET identities (friendbot-funded, never mainnet keys)
stellar keys generate asg-owner --network testnet
stellar keys generate asg-agent --network testnet
stellar keys generate asg-recipient --network testnet
# fund each via https://friendbot.stellar.org/?addr=<public-key>

npm install
node scripts/deploy-testnet.mjs
```

The deploy script uploads the Wasm, creates the contract, initializes
policy (per-tx 1 XLM, daily 2.5 XLM), allowlists the recipient, funds
100 testnet XLM escrow, then runs propose -> rejected execute ->
exact approve -> execute -> rejected replay.

## Honest limitations

- Testnet only so far; no mainnet deployment, no audit.
- Native XLM (SAC) only; no SEP-41 token choice yet.
- Single owner / single agent; no multisig or smart-account delegation yet.
- Daily window is UTC-day based on ledger timestamp.
- Frontend is a browser simulation of the state machine plus live testnet evidence links; wallet signing in the UI is not wired yet.

## Layout

- `contracts/spend-guard/src/lib.rs` — Soroban contract + unit tests
- `scripts/deploy-testnet.mjs` — deploy + end-to-end demo (JS SDK)
- `evidence-testnet.json` — recorded testnet deployment evidence
- `docs/index.html` — one-page demo UI (GitHub Pages-ready)
