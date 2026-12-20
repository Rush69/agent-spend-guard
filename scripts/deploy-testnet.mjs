// Deploy + end-to-end demo on Stellar TESTNET only.
// Reads throwaway testnet identities created by `stellar keys generate`
// from ~/.config/stellar/identity/<alias>.toml — secrets never printed.
import fs from "node:fs";
import os from "node:os";
import crypto from "node:crypto";
import * as StellarSdk from "@stellar/stellar-sdk";

const RPC = "https://soroban-testnet.stellar.org";
const server = new StellarSdk.rpc.Server(RPC);
const NET = StellarSdk.Networks.TESTNET;
const NATIVE_SAC = "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC";

import { execFileSync } from "node:child_process";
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

async function submit(sourceKp, op, label) {
  const account = await server.getAccount(sourceKp.publicKey());
  const tx = new StellarSdk.TransactionBuilder(account, {
    fee: "1000000",
    networkPassphrase: NET,
  })
    .addOperation(op)
    .setTimeout(120)
    .build();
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

async function simulateOnly(sourceKp, op, label) {
  const account = await server.getAccount(sourceKp.publicKey());
  const tx = new StellarSdk.TransactionBuilder(account, {
    fee: "1000000",
    networkPassphrase: NET,
  })
    .addOperation(op)
    .setTimeout(120)
    .build();
  const sim = await server.simulateTransaction(tx);
  const ok = !StellarSdk.rpc.Api.isSimulationError(sim);
  console.log(label, ok ? "simulation OK" : `simulation rejected: ${String(sim.error).slice(0, 200)}`);
  return ok;
}

const addr = (a) => StellarSdk.nativeToScVal(a, { type: "address" });
const i128 = (n) => StellarSdk.nativeToScVal(BigInt(n), { type: "i128" });
const call = (contractId, fn, args) =>
  StellarSdk.Operation.invokeContractFunction({ contract: contractId, function: fn, args });

// 1. Upload wasm
const wasm = fs.readFileSync("target/wasm32v1-none/release/spend_guard.wasm");
const up = await submit(owner, StellarSdk.Operation.uploadContractWasm({ wasm }), "upload-wasm");
const wasmHash = Buffer.from(StellarSdk.scValToNative(up.returnValue));
console.log("wasmHash", wasmHash.toString("hex"));

// 2. Create contract instance
const salt = crypto.randomBytes(32);
const created = await submit(
  owner,
  StellarSdk.Operation.createCustomContract({
    wasmHash,
    address: StellarSdk.Address.fromString(owner.publicKey()),
    salt,
  }),
  "create-contract"
);
const contractId = String(StellarSdk.scValToNative(created.returnValue));
console.log("CONTRACT_ID", contractId);

// 3. Init policy: per-tx 1 XLM, daily 2.5 XLM, expiry far future ledger
const latest = (await server.getLatestLedger()).sequence;
await submit(owner, call(contractId, "init", [
  addr(owner.publicKey()), addr(agent.publicKey()), addr(NATIVE_SAC),
  i128(10_000_000), i128(25_000_000),
  StellarSdk.nativeToScVal(latest + 500_000, { type: "u32" }),
]), "init");
await submit(owner, call(contractId, "set_recipient", [
  addr(recipient.publicKey()), StellarSdk.nativeToScVal(true, { type: "bool" }),
]), "allowlist-recipient");

// 4. Fund escrow: owner -> contract 100 XLM via native SAC
await submit(owner, call(NATIVE_SAC, "transfer", [
  addr(owner.publicKey()), addr(contractId), i128(1_000_000_000),
]), "fund-escrow-100xlm");

// 5. Agent proposes 0.5 XLM draft (NOT PAID)
const memoHash = crypto.createHash("sha256").update("invoice-001 demo").digest();
const prop = await submit(agent, call(contractId, "propose", [
  addr(recipient.publicKey()), i128(5_000_000),
  StellarSdk.nativeToScVal(memoHash, { type: "bytes" }),
]), "agent-propose-draft");
const intentId = StellarSdk.scValToNative(prop.returnValue);
console.log("intentId", intentId.toString());

// 6. Execute before approval must be rejected
await simulateOnly(agent, call(contractId, "execute", [
  StellarSdk.nativeToScVal(intentId, { type: "u64" }),
]), "execute-before-approve (expect reject)");

// 7. Owner exact-approves, agent executes once
await submit(owner, call(contractId, "approve", [
  StellarSdk.nativeToScVal(intentId, { type: "u64" }),
]), "owner-exact-approve");
const exec = await submit(agent, call(contractId, "execute", [
  StellarSdk.nativeToScVal(intentId, { type: "u64" }),
]), "agent-execute-once");

// 8. Replay must be rejected
await simulateOnly(agent, call(contractId, "execute", [
  StellarSdk.nativeToScVal(intentId, { type: "u64" }),
]), "replay-execute (expect reject)");

console.log(JSON.stringify({
  network: "testnet",
  contractId,
  owner: owner.publicKey(),
  agent: agent.publicKey(),
  recipient: recipient.publicKey(),
  intentId: intentId.toString(),
  executeTx: exec.hash,
}, null, 2));
fs.writeFileSync("evidence-testnet.json", JSON.stringify({
  network: "testnet", contractId, owner: owner.publicKey(),
  agent: agent.publicKey(), recipient: recipient.publicKey(),
  intentId: intentId.toString(), executeTx: exec.hash,
  wasmHash: wasmHash.toString("hex"),
}, null, 2));
