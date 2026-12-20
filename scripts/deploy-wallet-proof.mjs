// Deploy a FRESH IntentLock on Stellar TESTNET whose owner AND agent
// are the user's own Varial/Freighter wallet, ready for a real
// wallet-popup approve -> execute proof. No user secret is needed:
// the Soroban constructor sets owner/agent/policy/allowlist and seeds
// intent #0 (Draft, NOT PAID) atomically in the create-contract tx,
// signed by a throwaway deployer identity. Escrow is funded from the
// deployer. The user then signs approve (owner) and execute (agent)
// from their wallet — same address, both roles.
//
// Usage: node scripts/deploy-wallet-proof.mjs <G... wallet address>
import fs from "node:fs";
import os from "node:os";
import crypto from "node:crypto";
import { execFileSync } from "node:child_process";
import * as StellarSdk from "@stellar/stellar-sdk";

const WALLET = process.argv[2];
if (!WALLET || !StellarSdk.StrKey.isValidEd25519PublicKey(WALLET)) {
  console.error("usage: node scripts/deploy-wallet-proof.mjs <G... testnet wallet address>");
  process.exit(1);
}
const RPC = "https://soroban-testnet.stellar.org";
const server = new StellarSdk.rpc.Server(RPC);
const NET = StellarSdk.Networks.TESTNET;
const NATIVE_SAC = "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC";
const INTENT_STROOPS = 5_000_000; // 0.5 XLM
const ESCROW_STROOPS = 100_000_000; // 10 XLM

function loadKey(alias) {
  const secret = execFileSync(`${os.homedir()}/.local/bin/stellar`,
    ["keys", "secret", alias], { encoding: "utf8" }).trim().split(/\s+/).pop();
  return StellarSdk.Keypair.fromSecret(secret);
}
const deployer = loadKey("asg-owner"); // throwaway testnet deployer/funder
console.log("wallet (owner=agent=recipient)", WALLET);
console.log("deployer", deployer.publicKey());

// 1. Friendbot-fund the user wallet (no-op/error if already funded).
let friendbot = "skipped";
try {
  const r = await fetch(`https://friendbot.stellar.org/?addr=${WALLET}`);
  const body = await r.text();
  friendbot = r.ok ? "funded" : `http ${r.status}: ${body.slice(0, 160)}`;
} catch (e) { friendbot = `error: ${e.message}`; }
console.log("friendbot", friendbot);
const horizon = await (await fetch(
  `https://horizon-testnet.stellar.org/accounts/${WALLET}`)).json();
const balance = horizon.balances?.find((b) => b.asset_type === "native")?.balance;
console.log("wallet testnet balance", balance, "XLM");
if (!balance || Number(balance) <= 0) throw new Error("wallet not funded on testnet");

async function buildTx(sourceKp, op) {
  const account = await server.getAccount(sourceKp.publicKey());
  return new StellarSdk.TransactionBuilder(account, {
    fee: "1000000", networkPassphrase: NET,
  }).addOperation(op).setTimeout(120).build();
}
async function submit(sourceKp, op, label) {
  const tx = await buildTx(sourceKp, op);
  const sim = await server.simulateTransaction(tx);
  if (StellarSdk.rpc.Api.isSimulationError(sim))
    throw new Error(`${label} simulation failed: ${sim.error}`);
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
async function read(sourcePub, op, label) {
  const account = await server.getAccount(sourcePub);
  const tx = new StellarSdk.TransactionBuilder(account, {
    fee: "1000000", networkPassphrase: NET,
  }).addOperation(op).setTimeout(60).build();
  const sim = await server.simulateTransaction(tx);
  if (StellarSdk.rpc.Api.isSimulationError(sim))
    throw new Error(`${label} read failed: ${sim.error}`);
  const value = StellarSdk.scValToNative(sim.result.retval);
  console.log(label, JSON.stringify(value, (k, v) => (typeof v === "bigint" ? v.toString() : v)));
  return value;
}
async function simulateAs(sourcePub, op, label) {
  const account = await server.getAccount(sourcePub);
  const tx = new StellarSdk.TransactionBuilder(account, {
    fee: "1000000", networkPassphrase: NET,
  }).addOperation(op).setTimeout(60).build();
  const sim = await server.simulateTransaction(tx);
  const ok = !StellarSdk.rpc.Api.isSimulationError(sim);
  console.log(label, ok ? "simulation OK (signature still required)" : `rejected: ${String(sim.error).slice(0, 200)}`);
  return { ok, error: ok ? null : String(sim.error) };
}
const addr = (a) => StellarSdk.nativeToScVal(a, { type: "address" });
const i128 = (n) => StellarSdk.nativeToScVal(BigInt(n), { type: "i128" });
const u64 = (n) => StellarSdk.nativeToScVal(n, { type: "u64" });
const call = (contractId, fn, args) =>
  StellarSdk.Operation.invokeContractFunction({ contract: contractId, function: fn, args });
const plain = (v) => JSON.parse(JSON.stringify(v, (k, x) => (typeof x === "bigint" ? x.toString() : x)));

// 2. Upload wasm + create contract with constructor init:
//    owner = agent = recipient = user wallet, per-tx 1 XLM,
//    daily 2.5 XLM, allowlist wallet (policy v2), seed intent #0
//    Draft 0.5 XLM -> wallet.
const wasm = fs.readFileSync("target/wasm32v1-none/release/spend_guard.wasm");
const up = await submit(deployer, StellarSdk.Operation.uploadContractWasm({ wasm }), "upload-wasm");
const wasmHash = Buffer.from(StellarSdk.scValToNative(up.returnValue));
console.log("wasmHash", wasmHash.toString("hex"));
const latest = (await server.getLatestLedger()).sequence;
const expiry = latest + 500_000;
const memoHash = crypto.createHash("sha256").update("intentlock wallet-popup proof").digest();
const created = await submit(deployer, StellarSdk.Operation.createCustomContract({
  wasmHash,
  address: StellarSdk.Address.fromString(deployer.publicKey()),
  salt: crypto.randomBytes(32),
  constructorArgs: [
    addr(WALLET), addr(WALLET), addr(NATIVE_SAC),
    i128(10_000_000), i128(25_000_000),
    StellarSdk.nativeToScVal(expiry, { type: "u32" }),
    addr(WALLET), i128(INTENT_STROOPS),
    StellarSdk.nativeToScVal(memoHash, { type: "bytes" }),
  ],
}), "create-contract-constructor-owner-agent-wallet");
const contractId = String(StellarSdk.scValToNative(created.returnValue));
console.log("CONTRACT_ID", contractId);

// 3. Fund escrow 10 XLM from deployer.
const fund = await submit(deployer, call(NATIVE_SAC, "transfer", [
  addr(deployer.publicKey()), addr(contractId), i128(ESCROW_STROOPS),
]), "fund-escrow-10xlm");

// 4. Verify state + that approve simulates OK as the wallet and
//    execute-before-approve rejects #11.
const policy = plain(await read(WALLET, call(contractId, "get_policy", []), "policy"));
const intent = plain(await read(WALLET, call(contractId, "get_intent", [u64(0)]), "intent-0"));
const escrow = plain(await read(WALLET, call(contractId, "balance", []), "escrow-balance"));
const allowed = plain(await read(WALLET, call(contractId, "is_allowed", [addr(WALLET)]), "is-allowed-wallet"));
const approveSim = await simulateAs(WALLET, call(contractId, "approve", [u64(0)]),
  "approve-as-wallet (expect OK)");
const executeSim = await simulateAs(WALLET, call(contractId, "execute", [u64(0)]),
  "execute-before-approve-as-wallet (expect reject #11)");

const evidence = {
  network: "testnet",
  purpose: "wallet-popup proof: owner=agent=recipient=user wallet, intent #0 Draft ready to approve/execute",
  contractId,
  explorer: `https://stellar.expert/explorer/testnet/contract/${contractId}`,
  wallet: WALLET,
  owner: WALLET, agent: WALLET, recipient: WALLET,
  deployer: deployer.publicKey(),
  friendbot, walletBalanceXlm: balance,
  createTx: created.hash, fundEscrowTx: fund.hash,
  escrowStroops: String(escrow), intentId: "0",
  intentAmountStroops: String(INTENT_STROOPS),
  policy, intent, isAllowed: allowed, expiryLedger: expiry,
  approveSimulationOk: approveSim.ok,
  executeBeforeApprove: executeSim.ok ? "UNEXPECTED OK" : executeSim.error,
  wasmHash: wasmHash.toString("hex"),
  recordedAt: new Date().toISOString(),
};
fs.writeFileSync("evidence-wallet-proof.json", JSON.stringify(evidence, null, 2) + "\n");
console.log(JSON.stringify(evidence, null, 2));
