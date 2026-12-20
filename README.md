# IntentLock — Policy-Recheck Escrow

> Repo/crate slug retained from initial draft (`agent-spend-guard` / `spend-guard`); product name is **IntentLock**.

**Live app:** https://rush69.github.io/agent-spend-guard/ — read-only
on-chain proof by default (phone-friendly, no wallet needed); wallet
signing uses the Varial/Freighter browser extension.

Exact-approval payment guardrail for AI agents on Stellar (Soroban),
with **policy-version binding**: approval snapshots the policy version
and per-tx cap, and execution re-checks current policy. If policy
drifted after approval and now blocks the payment, execute fails with
a typed `PolicyDrifted*` error — an audit-ready diff, not a generic
rejection.

> Approved under **Policy v2** (cap 1.0 XLM, ACTIVE) → execute attempted
> under **Policy v3** (cap 0.4 XLM, Δ −0.6) → **BLOCKED:
> #13 PolicyDriftedCapExceeded**. Proven on testnet below.

**The problem:** prompt injection (or a compromised agent) can propose
payments, and a human approval can go stale — the owner tightens policy
*after* approving, but a naive approval queue still pays out under the
old rules. IntentLock closes that TOCTOU gap on-chain.

Flow: agent `propose` (Draft, NOT PAID) -> owner `approve` exact intent
id (snapshots `policy_version` + cap) -> agent `execute` once, policy
re-checked at execution. Replay rejected. Owner can `revoke`,
`set_paused`, `set_caps`, `set_recipient`, `set_expiry` anytime;
`approve` itself re-checks current policy (plain error codes), and
owner-only `withdraw(amount)` / `sweep()` recover escrow even while
paused or after expiry — preventing lockup from stale/unexecuted
intents while the owner key is accessible (single owner: a lost
owner key still locks escrow; no multisig/dead-man switch yet).
Trade-off: owner can withdraw escrow backing an Approved intent,
so “approved = guaranteed paid” depends on the owner. Every
state-changing entry point extends instance + touched persistent
storage TTL (`extend_ttl`, threshold 50k / extend-to 250k ledgers). Every real policy
change bumps `policy_version` (no-op writes do not) and emits a
`PolicyChanged` event.

## Contracts (testnet)

| Contract | ID | Role |
|---|---|---|
| **Wallet contract** (demo popup; one wallet = owner + agent) | [`CBAKBDSVMPRVCI3JIQ53TEON66ZL2IS67EDOP26SHJT622Z7GF47XQLV`](https://stellar.expert/explorer/testnet/contract/CBAKBDSVMPRVCI3JIQ53TEON66ZL2IS67EDOP26SHJT622Z7GF47XQLV) | approve SUCCESS [092f140e…](https://stellar.expert/explorer/testnet/tx/092f140ef6b78d434b1bd9afd752816080345eaa567978be93006bfaef72ba7a), execute SUCCESS [fd8abfff…](https://stellar.expert/explorer/testnet/tx/fd8abfffce7a430d03c6fa18d14d5750ded3204d1d9a84d481219912ccff9a6f) |
| **Proof contract** (hardened post-audit; owner/agent roles separate; TOCTOU + recovery sequence) | [`CCLPUEJJLXTDZ4T6INMG5Z262QHRHUSB4UCGAV6I2SGPOPQGRICQIDAT`](https://stellar.expert/explorer/testnet/contract/CCLPUEJJLXTDZ4T6INMG5Z262QHRHUSB4UCGAV6I2SGPOPQGRICQIDAT) | execute(0) Successful [076ea36b…](https://stellar.expert/explorer/testnet/tx/076ea36bfe208c0d1c11eea1db874152e37c82406ef51e35f574676165dd57f3), drift rejects #13/#14/#15/#16, approve-under-violated-policy #7, owner withdraw [299f8b0e…](https://stellar.expert/explorer/testnet/tx/299f8b0e35ee8fee7ee97605c3ce81b5526d02eb49681e81ed98a389c9b64d45) |
| Previous proof contract (pre-hardening recording in demo video) | [`CB75GIKZHGS2NPLV5EUE57CIKGYY77FQXCWFDHES3JHEMJKO7SAQKWIW`](https://stellar.expert/explorer/testnet/contract/CB75GIKZHGS2NPLV5EUE57CIKGYY77FQXCWFDHES3JHEMJKO7SAQKWIW) | execute(0) Successful [cbe8c07b…](https://stellar.expert/explorer/testnet/tx/cbe8c07b16d6d7c76360770d60c9ed608e1dd12aaf39ec63889d62f5a5dd59b9) |

## Testnet proof (20 Dec 2026)

Contract: [`CCLPUEJJLXTDZ4T6INMG5Z262QHRHUSB4UCGAV6I2SGPOPQGRICQIDAT`](https://stellar.expert/explorer/testnet/contract/CCLPUEJJLXTDZ4T6INMG5Z262QHRHUSB4UCGAV6I2SGPOPQGRICQIDAT) (hardened redeploy after independent audit; previous recording contract `CB75GIKZHGS2NPLV5EUE57CIKGYY77FQXCWFDHES3JHEMJKO7SAQKWIW` archived in `evidence-testnet-v24.json`)

| Step | Evidence |
|---|---|
| Agent proposes 1 XLM draft (NOT PAID) | intent #0, escrow funded 100 XLM |
| Execute before approval | rejected **#11 IntentNotApproved** |
| Owner exact-approves (snapshot: policy v2, cap 1.0 XLM) | [tx ff82760c…](https://stellar.expert/explorer/testnet/tx/ff82760c3d794d9bcac7a59a3a9f7bb1961de6c2cfe0d94e291a5a9d23405865) |
| Owner lowers cap 1.0 → 0.4 XLM after approval (policy v3) | [tx 51275941…](https://stellar.expert/explorer/testnet/tx/51275941f3554af28cbc136d8ad0fbef84da216dfa9ed44f94f45fd80b99c30f) |
| Execute approved intent under drifted policy | rejected **#13 PolicyDriftedCapExceeded** |
| Pause after approval (policy v5) | execute rejected **#15 PolicyDriftedPaused** |
| Unpause, execute exactly once (1 XLM escrow → recipient) | [tx 076ea36b…](https://stellar.expert/explorer/testnet/tx/076ea36bfe208c0d1c11eea1db874152e37c82406ef51e35f574676165dd57f3) |
| Replay same intent | rejected **#12 AlreadyExecuted** |
| Intent #1 (0.5 XLM): allowlist revoked after approval | execute rejected **#14 PolicyDriftedAllowlistRemoved** |
| Allowlist restored, execute intent #1 0.5 XLM (spent today 1.0 + 0.5 = 1.5 XLM) | [tx 926585e0…](https://stellar.expert/explorer/testnet/tx/926585e0fa34106848a0cd58addecd5bbfaf3ae04fa1759ff30a2375f8a2d8a8) |
| Approve intent while cap already lowered below amount | rejected **#7 PerTxCapExceeded** (approve re-checks policy) |
| Daily cap lowered 2.5 → 1.0 XLM after approval (intent #2; spent 1.5 + approved 1.0) | execute rejected **#16 PolicyDriftedDailyCapExceeded** ([lower tx c47dc20d…](https://stellar.expert/explorer/testnet/tx/c47dc20d31186e18f8be4004557d264e448916abac3bb691bd9a72df69822c6b); daily cap restored, intent left Approved) |
| Owner withdraw 1 XLM (recovery path) | [tx 299f8b0e…](https://stellar.expert/explorer/testnet/tx/299f8b0e35ee8fee7ee97605c3ce81b5526d02eb49681e81ed98a389c9b64d45), escrow 97.5 XLM after |

Rejections are proven by RPC simulation against the live contract —
the codes are the contract's own `Error(Contract, #N)` responses,
recorded verbatim in [`evidence-testnet.json`](evidence-testnet.json)
with the policy snapshots before/after each change. Successful steps
have real tx hashes. Reproduce the whole sequence with
`node scripts/deploy-testnet.mjs` (deploys a fresh instance).

Policy-version binding is an **audit snapshot, not automatic cancellation**: if the cap is *raised* after approval, execute still succeeds because current policy is satisfied (proven by `cap_raised_after_approve_execute_still_ok`). Only drift that makes the approved intent violate current policy blocks, with a typed error.

### Fresh wallet-proof contract (20 Dec 2026)

The recorded proof above uses throwaway script keys, so a second
contract was deployed for a real wallet popup:
[`CBAKBDSVMPRVCI3JIQ53TEON66ZL2IS67EDOP26SHJT622Z7GF47XQLV`](https://stellar.expert/explorer/testnet/contract/CBAKBDSVMPRVCI3JIQ53TEON66ZL2IS67EDOP26SHJT622Z7GF47XQLV)
— owner = agent = recipient =
`GCE7PRSYMYAOKYJPO7GTQZQ3S6UZPI4XXZBM6FQX23NOJMLKP5IMNS3P` (the builder's testnet wallet),
escrow funded **10 XLM**, policy **v2** (per-tx cap 1 XLM, daily
2.5 XLM), intent **#0 0.5 XLM** approved and executed from the live UI's wallet card. Deployment is atomic via the
Soroban constructor (owner/agent/policy/allowlist + seeded Draft
intent in the create-contract tx, signed by a throwaway deployer —
no user secret needed); execute-before-approve rejected `#11` before approval. **Wallet
popup proof completed 20 Dec 2026**, recorded by the wallet owner:
approve SUCCESS
[`092f140e…`](https://stellar.expert/explorer/testnet/tx/092f140ef6b78d434b1bd9afd752816080345eaa567978be93006bfaef72ba7a),
execute SUCCESS
[`fd8abfff…`](https://stellar.expert/explorer/testnet/tx/fd8abfffce7a430d03c6fa18d14d5750ded3204d1d9a84d481219912ccff9a6f).
Evidence: [`evidence-wallet-proof.json`](evidence-wallet-proof.json),
reproduce with `node scripts/deploy-wallet-proof.mjs <G... address>`.

Approve re-checks current policy in full — paused `#3`, expired
`#4`, allowlist `#5`, per-tx cap `#7`, daily cap `#8` — with plain
codes, since no approval snapshot exists yet.

### Hardening scope — proven on testnet vs unit-covered

**Proven on testnet vs unit tests:** proven on testnet — drift
`#13`–`#16`, approve-under-violated-policy `#7`, replay `#12`,
execute-before-approve `#11`, owner `withdraw` (tx above).
Covered by unit tests (`cargo test` 30/30), not yet exercised on
testnet — `sweep()`, `set_expiry`, and approve re-checks
`#3`/`#4`/`#5`/`#8`. The wallet contract `CBAKBDSV…7XQLV` was
deployed before the post-audit hardening (pre-hardening WASM, the
24-test build); the hardened build is the proof contract
`CCLPUEJJ…IDAT` above.

Typed drift errors (all four proven on-chain above): `#13 PolicyDriftedCapExceeded`,
`#14 PolicyDriftedAllowlistRemoved`, `#15 PolicyDriftedPaused`,
`#16 PolicyDriftedDailyCapExceeded`. Non-drift failures keep their
plain codes (`#3 Paused`, `#7 PerTxCapExceeded`, …), so a UI can tell
"policy changed under this approval" apart from "never valid".
Events: `IntentDraft`, `IntentApproved` (with snapshot),
`IntentExecuted`, `PolicyChanged`, `PolicyDriftBlocked` (emitted
before the typed error; visible in simulation diagnostics — a failed
tx does not persist events, so the error code + on-chain snapshots
are the durable audit trail).

## Tests

`cargo test` — **30/30**:

- draft NOT PAID (balances unchanged), approve → execute once, replay
- policy version starts at 1, bumps only on real change (no-op writes)
- approval snapshots version + cap
- TOCTOU typed drift: cap lowered, pause, allowlist revoked, daily
  cap lowered — all after approval; cap *raised* after approval still
  executes
- approve re-checks current policy: paused / cap-lowered /
  allowlist-removed at approval time reject with plain codes
- owner `withdraw` partial + `sweep` full, invalid/over-balance
  amounts, unauthorized caller, recovery after expiry+pause,
  `set_expiry` extension + version bump
- storage TTL extended (instance + persistent intent/allowlist)
- boundaries: 0 / negative / cap+1 stroop / exact cap / daily
  exact-fill / remaining+1 stroop
- daily cap UTC-day rollover (23:59:59 same day vs exact boundary)
- expiry exact ledger OK, one past expired
- double-approve / double-execute / revoke-after-execute
- unauthorized callers (no auth), owner-vs-agent auth separation
- constructor seeds Draft intent #0 (owner == agent case), invalid caps panic at deploy; invalid `set_caps` rejected, version unchanged
- multiple intents independent, `get_policy` snapshot, policy event

## Run

```bash
rustup target add wasm32v1-none
cargo test
cargo build --target wasm32v1-none --release -p spend-guard
npm install
node scripts/deploy-testnet.mjs   # recorded TOCTOU proof sequence
node scripts/deploy-wallet-proof.mjs <G... address>  # fresh owner=agent=wallet contract + seeded Draft intent
```

UI: `docs/index.html`, live at https://rush69.github.io/agent-spend-guard/
(GitHub Pages, `main`/`docs`). Default view is **read-only
on-chain proof** — live policy version/caps/spent/escrow balance and
the intent #0 policy diff pulled from Soroban testnet RPC, no wallet
needed, phone-friendly. Wallet signing (Varial/Freighter) uses the
browser extension and is labelled as such; rejections display
the raw contract error code from RPC simulation. The “Try without wallet”
panel is badged **SIMULATED · NO CHAIN TX** and mirrors the
policy-version logic locally.

## Known limitations

- **Custodial escrow**: the contract holds XLM; this is not a
  non-custodial `__check_auth` smart account. Trade-off: simple,
  auditable policy re-check with version binding; risk: contract bug
  = escrow at risk. Testnet only, unaudited.
- Native XLM (SAC) only; no USDC/multi-token yet.
- Single owner / single agent; no multisig or delegation yet.
- Human approval per intent by design (anti-injection): this is a
  two-step approval escrow, not an autonomous spending firewall.
- Daily window is UTC-day based on ledger timestamp.
- No owner/agent rotation or contract upgrade path yet; recovery is
  owner `withdraw`/`sweep` + redeploy. TTL extension is opportunistic
  (on state-changing calls), not a keeper service.
- Wallet signing needs the Varial/Freighter extension (desktop, or a
  mobile browser that supports extensions); without it, phones get the
  read-only proof + simulated preview.
- Drift-blocked events do not persist on a failed tx (Soroban rolls
  back); the typed error code plus approval/current snapshots are
  the audit trail.

## Layout

- `contracts/spend-guard/src/lib.rs` — Soroban contract + 30 tests
- `scripts/deploy-testnet.mjs` — deploy + policy-drift proof sequence
- `evidence-testnet.json` — recorded TOCTOU proof evidence (txs, codes, snapshots)
- `evidence-testnet-v24.json` — archived pre-hardening proof evidence (previous contract `CB75GIKZ…KWIW`, 24-test build)
- `scripts/deploy-wallet-proof.mjs` + `evidence-wallet-proof.json` — fresh wallet-owner contract deployment
- `docs/index.html` — demo UI (read-only proof, wallet signing, badged simulation)
