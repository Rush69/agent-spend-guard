# IntentLock — Policy-Recheck Escrow

Exact-approval payment guardrail for AI agents on Stellar (Soroban).
Formerly sketched as "AgentSpendGuard"; renamed to avoid collision with
existing projects of that name.

**The twist — TOCTOU defense:** approval is not a blank cheque. Policy
(per-tx cap, daily cap, allowlist, expiry, pause) is re-checked *at
execution time*. If the owner lowers the cap or pauses after approving,
the agent's execute is rejected on-chain even though the intent was
approved. Prompt injection can propose; it cannot approve, and it
cannot outrun a policy change.

Flow: agent `propose` (Draft, NOT PAID) -> owner `approve` exact
intent id -> agent `execute` once. Replay rejected. Owner can
`revoke`, `set_paused`, `set_caps`, `set_recipient` anytime.

## Testnet proof (20 Dec 2026)

- Contract: `CCFL7UD73B373TX7NKJQ7B66DQCQDBET4WWG3735TIO6TRZ5RK2735D6`
- Propose 1 XLM draft, execute-before-approve rejected **#11**
- Owner exact approve tx: `0f1267a973a0e5d14be1cf7474b2adb724c17169dbfbf03ec7e6ef0af7c1db6b`
- **TOCTOU:** owner lowers cap 1 -> 0.4 XLM after approval
  (tx `c9b285ded598e22265296503361d0cdf08daff5ca75d589fd8e2f0b8344cad01`), execute rejected **#7 PerTxCapExceeded**
- Pause after approve, execute rejected **#3 Paused**
- Unpause, execute once tx: `d757c9597ae300571885ca665a9049dfb210725deb17a824255fd91acac70f71` (1 XLM escrow -> recipient)
- Replay rejected **#12 AlreadyExecuted**
- Explorer: https://stellar.expert/explorer/testnet/contract/CCFL7UD73B373TX7NKJQ7B66DQCQDBET4WWG3735TIO6TRZ5RK2735D6
- Full evidence: `evidence-testnet.json`

Rejected executions are proven by RPC simulation against the live
contract (simulation error = contract error code); successful steps
have real tx hashes above.

## Tests

`cargo test` — 7/7: draft/approve/execute/replay, caps+allowlist+pause,
TOCTOU cap-lowered-after-approve, TOCTOU pause/allowlist-removal,
boundary amounts (0, negative, cap+1 stroop, exact cap, daily cap
exact-fill), expiry/revoked/unknown/double-approve, unauthorized caller.

## Run

```bash
rustup target add wasm32v1-none
cargo test
stellar contract build
npm install
node scripts/deploy-testnet.mjs   # throwaway testnet identities via stellar keys
```

UI: `docs/index.html` — LIVE TESTNET panel wires Varial/Freighter
wallet signing (connect, sign approve/execute XDR, submit to Soroban
RPC); SIMULATED panel is clearly badged and touches no chain.

## Honest limitations

- **Custodial escrow**: the contract holds XLM; this is not a
  non-custodial `__check_auth` smart account. Trade-off: simple,
  auditable policy re-check; risk: contract bug = escrow at risk.
- Testnet only, unaudited, native XLM (SAC) only.
- Single owner / single agent; no multisig or delegation yet.
- Human approval per intent by design (anti-injection), so this is a
  two-step approval escrow, not an autonomous spending firewall.
- Daily window is UTC-day based on ledger timestamp.

## Layout

- `contracts/spend-guard/src/lib.rs` — Soroban contract + tests
- `scripts/deploy-testnet.mjs` — deploy + TOCTOU end-to-end proof
- `evidence-testnet.json` — recorded testnet evidence
- `docs/index.html` — demo UI (live wallet + badged simulation)
