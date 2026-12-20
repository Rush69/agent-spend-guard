// Deploy + end-to-end TOCTOU / policy-drift proof on Stellar TESTNET only.
// Reads throwaway testnet identities created by `stellar keys generate`
// from ~/.config/stellar/identity/<alias>.toml — secrets never printed.
//
// Proof sequence:
//   propose 1 XLM draft -> execute-before-approve rejected #11
//   owner exact-approve (snapshots policy_version + cap)
//   owner lowers cap 1.0 -> 0.4 XLM -> execute rejected
//     #13 PolicyDriftedCapExceeded
//   restore cap, owner pauses -> execute rejected #15 PolicyDriftedPaused
//   unpause -> execute once (real tx) -> replay rejected #12
//   second intent: allowlist revoked after approve -> execute rejected
//     #14 PolicyDriftedAllowlistRemoved -> re-allow -> execute (real tx)
import fs from "node:fs";
import os from "node:os";
import crypto from "node:crypto";
import { execFileSync } from "node:child_process";
import * as StellarSdk from "@stellar/stellar-sdk";

const RPC = "https://soroban-testnet.stellar.org";
const server = new StellarSdk.rpc.Server(RPC);
const NET = StellarSdk.Networks.TESTNET;
const NATIVE_SAC = "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC";

function loadKey(alias) {
  const secret = execFileSync(`${os.homedir()}/.local/bin/stellar`,
    ["keys", "secret", alias], { encoding: "utf8" }).trim().split(/\s+/).pop();
  return StellarSdk.Keypair.fromSecret(secret);
}
const owner = loadKey("asg-owner");
const agent = loadKey("asg-agent");
const recipient = loadKey("asg-recipient");
console.log("owner", owner.publicKey());
console.log("agent", agent.publicKey());
console.log("recipient", recipient.publicKey());

async function buildTx(sourceKp, op) {
  const account = await server.getAccount(sourceKp.publicKey());
  return new StellarSdk.TransactionBuilder(account, {
    fee: "1000000",
    networkPassphrase: NET,
  }).addOperation(op).setTimeout(120).build();
}

async function submit(sourceKp, op, label) {
  const tx = await buildTx(sourceKp, op);
  const sim = await server.simulateTransaction(tx);
  if (StellarSdk.rpc.Api.isSimulationError(sim)) {
    throw new Error(`${label} simulation failed: ${sim.error}`);
  }
  const prepared = StellarSdk.rpc.assembleTransaction(tx, sim).build();
  prepared.sign(sourceKp);
  const sent = await server.sendTransaction(prepared);
  if (sent.status === "ERROR") throw new Error(`${label} send ERROR ${JSON.stringify(sent)}`);
  let got = await server.getTransaction(sent.hash);
  for (let i = 0; i < 30 && got.status === "NOT_FOUND"; i++) {
    await new Promise((r) => setTimeout(r, 2000));
    got = await server.getTransaction(sent.hash);
  }
  console.log(label, got.status, sent.hash);
  if (got.status !== "SUCCESS") throw new Error(`${label} not SUCCESS: ${got.status}`);
  return { hash: sent.hash, returnValue: got.returnValue };
}

// Simulate only; returns { ok, error } with the raw RPC error string so
// the contract error code (Error(Contract, #N)) is recorded verbatim.
async function simulateOnly(sourceKp, op, label) {
  const tx = await buildTx(sourceKp, op);
  const sim = await server.simulateTransaction(tx);
  const ok = !StellarSdk.rpc.Api.isSimulationError(sim);
  const error = ok ? null : String(sim.error);
  console.log(label, ok ? "simulation OK" : `simulation rejected: ${error.slice(0, 220)}`);
  return { ok, error };
}

// Read-only contract getter via simulation.
async function read(sourceKp, op, label) {
  const tx = await buildTx(sourceKp, op);
  const sim = await server.simulateTransaction(tx);
  if (StellarSdk.rpc.Api.isSimulationError(sim)) {
    throw new Error(`${label} read failed: ${sim.error}`);
  }
  const value = StellarSdk.scValToNative(sim.result.retval);
  console.log(label, JSON.stringify(value, (k, v) => (typeof v === "bigint" ? v.toString() : v)));
  return value;
}

const addr = (a) => StellarSdk.nativeToScVal(a, { type: "address" });
const i128 = (n) => StellarSdk.nativeToScVal(BigInt(n), { type: "i128" });
const u64 = (n) => StellarSdk.nativeToScVal(n, { type: "u64" });
const bool = (b) => StellarSdk.nativeToScVal(b, { type: "bool" });
const call = (contractId, fn, args) =>
  StellarSdk.Operation.invokeContractFunction({ contract: contractId, function: fn, args });
const plain = (v) => JSON.parse(JSON.stringify(v, (k, x) => (typeof x === "bigint" ? x.toString() : x)));

// 1. Upload wasm + create contract instance
const wasm = fs.readFileSync("target/wasm32v1-none/release/spend_guard.wasm");
const up = await submit(owner, StellarSdk.Operation.uploadContractWasm({ wasm }), "upload-wasm");
const wasmHash = Buffer.from(StellarSdk.scValToNative(up.returnValue));
console.log("wasmHash", wasmHash.toString("hex"));
const latest0 = (await server.getLatestLedger()).sequence;
const created = await submit(owner, StellarSdk.Operation.createCustomContract({
  wasmHash,
  address: StellarSdk.Address.fromString(owner.publicKey()),
  salt: crypto.randomBytes(32),
  constructorArgs: [
    addr(owner.publicKey()), addr(agent.publicKey()), addr(NATIVE_SAC),
    i128(10_000_000), i128(25_000_000),
    StellarSdk.nativeToScVal(latest0 + 500_000, { type: "u32" }),
    addr(recipient.publicKey()), i128(0),
    StellarSdk.nativeToScVal(Buffer.alloc(32), { type: "bytes" }),
  ],
}), "create-contract-constructor-init-v2");
const contractId = String(StellarSdk.scValToNative(created.returnValue));
console.log("CONTRACT_ID", contractId);

// 2. Constructor already set policy + allowlist (v2). Fund escrow.
await submit(owner, call(NATIVE_SAC, "transfer", [
  addr(owner.publicKey()), addr(contractId), i128(1_000_000_000),
]), "fund-escrow-100xlm");
const policyAfterInit = plain(await read(owner, call(contractId, "get_policy", []), "policy-after-init"));

// 3. Agent proposes 1 XLM draft (exactly per-tx cap, NOT PAID)
const memoHash = crypto.createHash("sha256").update("invoice-001 demo").digest();
const prop = await submit(agent, call(contractId, "propose", [
  addr(recipient.publicKey()), i128(10_000_000),
  StellarSdk.nativeToScVal(memoHash, { type: "bytes" }),
]), "agent-propose-draft-1xlm");
const intentId = StellarSdk.scValToNative(prop.returnValue);
console.log("intentId", intentId.toString());

// 4. Execute before approval must be rejected (#11)
const rejBefore = await simulateOnly(agent, call(contractId, "execute", [u64(intentId)]),
  "execute-before-approve (expect reject #11)");

// 5. Owner exact-approves; snapshot = policy v2, cap 1 XLM
const approveTx = await submit(owner, call(contractId, "approve", [u64(intentId)]), "owner-exact-approve");
const intentAfterApprove = plain(await read(owner, call(contractId, "get_intent", [u64(intentId)]),
  "intent-after-approve"));

// 6. TOCTOU killer: cap 1.0 -> 0.4 XLM after approval (v3).
//    Execute must fail #13 PolicyDriftedCapExceeded.
const capTx = await submit(owner, call(contractId, "set_caps", [i128(4_000_000), i128(25_000_000)]),
  "owner-lowers-cap-after-approve-v3");
const policyAfterCapLower = plain(await read(owner, call(contractId, "get_policy", []), "policy-after-cap-lower"));
const rejDriftCap = await simulateOnly(agent, call(contractId, "execute", [u64(intentId)]),
  "TOCTOU execute after cap lowered (expect reject #13)");

// 7. Restore cap (v4), pause after approval (v5): execute #15 PolicyDriftedPaused
await submit(owner, call(contractId, "set_caps", [i128(10_000_000), i128(25_000_000)]), "owner-restores-cap-v4");
await submit(owner, call(contractId, "set_paused", [bool(true)]), "owner-pauses-v5");
const rejDriftPause = await simulateOnly(agent, call(contractId, "execute", [u64(intentId)]),
  "execute while paused after approve (expect reject #15)");
await submit(owner, call(contractId, "set_paused", [bool(false)]), "owner-unpauses-v6");

// 8. Execute once for real, replay rejected (#12)
const exec = await submit(agent, call(contractId, "execute", [u64(intentId)]), "agent-execute-once");
const rejReplay = await simulateOnly(agent, call(contractId, "execute", [u64(intentId)]),
  "replay-execute (expect reject #12)");

// 9. Second intent: allowlist revoked after approval -> #14, then restored.
const prop2 = await submit(agent, call(contractId, "propose", [
  addr(recipient.publicKey()), i128(5_000_000),
  StellarSdk.nativeToScVal(crypto.createHash("sha256").update("invoice-002 demo").digest(), { type: "bytes" }),
]), "agent-propose-draft-0.5xlm");
const intent2Id = StellarSdk.scValToNative(prop2.returnValue);
await submit(owner, call(contractId, "approve", [u64(intent2Id)]), "owner-exact-approve-2");
await submit(owner, call(contractId, "set_recipient", [addr(recipient.publicKey()), bool(false)]),
  "owner-revokes-allowlist-after-approve");
const rejDriftAllow = await simulateOnly(agent, call(contractId, "execute", [u64(intent2Id)]),
  "execute after allowlist revoked (expect reject #14)");
await submit(owner, call(contractId, "set_recipient", [addr(recipient.publicKey()), bool(true)]),
  "owner-restores-allowlist");
const exec2 = await submit(agent, call(contractId, "execute", [u64(intent2Id)]), "agent-execute-second");
const policyFinal = plain(await read(owner, call(contractId, "get_policy", []), "policy-final"));

// 10. Hardening proof (post-audit I-01/I-03): approve must reject when
//     current policy already blocks the intent; owner withdraw works.
const prop3 = await submit(agent, call(contractId, "propose", [
  addr(recipient.publicKey()), i128(10_000_000),
  StellarSdk.nativeToScVal(crypto.createHash("sha256").update("invoice-003 hardening").digest(), { type: "bytes" }),
]), "agent-propose-draft-hardening-1xlm");
const intent3Id = StellarSdk.scValToNative(prop3.returnValue);
await submit(owner, call(contractId, "set_caps", [i128(4_000_000), i128(25_000_000)]),
  "owner-lowers-cap-before-approve");
const rejApprove = await simulateOnly(owner, call(contractId, "approve", [u64(intent3Id)]),
  "approve under violated policy (expect reject #7)");
await submit(owner, call(contractId, "set_caps", [i128(10_000_000), i128(25_000_000)]),
  "owner-restores-cap-hardening");
const withdrawTx = await submit(owner, call(contractId, "withdraw", [i128(10_000_000)]),
  "owner-withdraw-1xlm-recovery");
const escrowAfterWithdraw = plain(await read(owner, call(contractId, "balance", []), "escrow-after-withdraw"));
const policyHardened = plain(await read(owner, call(contractId, "get_policy", []), "policy-hardened"));

const expect = (r, code, name) =>
  !r.ok && r.error.includes(`#${code}`) ? `rejected #${code} ${name}` : `UNEXPECTED: ${r.error}`;
const evidence = {
  network: "testnet",
  contractId,
  explorer: `https://stellar.expert/explorer/testnet/contract/${contractId}`,
  owner: owner.publicKey(),
  agent: agent.publicKey(),
  recipient: recipient.publicKey(),
  intentId: intentId.toString(),
  intent2Id: intent2Id.toString(),
  approveTx: approveTx.hash,
  capLowerTx: capTx.hash,
  executeTx: exec.hash,
  execute2Tx: exec2.hash,
  policyAfterInit,
  intentAfterApprove,
  policyAfterCapLower,
  policyFinal,
  hardening: {
    intent3Id: intent3Id.toString(),
    approveUnderViolatedPolicy: expect(rejApprove, 7, "PerTxCapExceeded"),
    approveUnderViolatedPolicyError: rejApprove.error,
    withdrawTx: withdrawTx.hash,
    withdrawStroops: "10000000",
    escrowAfterWithdrawStroops: String(escrowAfterWithdraw),
    policyHardened,
    ttl: "extend_ttl on instance+persistent in every state-changing entry point (threshold 50000, extend_to 250000 ledgers)",
  },
  rejectedSimulations: {
    executeBeforeApprove: expect(rejBefore, 11, "IntentNotApproved"),
    policyDriftedCapExceeded: expect(rejDriftCap, 13, "PolicyDriftedCapExceeded"),
    policyDriftedPaused: expect(rejDriftPause, 15, "PolicyDriftedPaused"),
    policyDriftedAllowlistRemoved: expect(rejDriftAllow, 14, "PolicyDriftedAllowlistRemoved"),
    replay: expect(rejReplay, 12, "AlreadyExecuted"),
  },
  rejectedSimulationErrors: {
    executeBeforeApprove: rejBefore.error,
    policyDriftedCapExceeded: rejDriftCap.error,
    policyDriftedPaused: rejDriftPause.error,
    policyDriftedAllowlistRemoved: rejDriftAllow.error,
    replay: rejReplay.error,
  },
  wasmHash: wasmHash.toString("hex"),
  recordedAt: new Date().toISOString(),
};
console.log(JSON.stringify(evidence, null, 2));
fs.writeFileSync("evidence-testnet.json", JSON.stringify(evidence, null, 2) + "\n");
