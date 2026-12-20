// Supplemental #16 proof on existing hardened testnet contract.
// Approve intent #2 (1 XLM; spent today 1.5 + 1.0 = daily cap 2.5 exact),
// lower daily cap to 1.0 after approval, execute simulation must reject
// #16 PolicyDriftedDailyCapExceeded. Restores daily cap; does not execute.
import fs from "node:fs";
import os from "node:os";
import { execFileSync } from "node:child_process";
import * as StellarSdk from "@stellar/stellar-sdk";
const server = new StellarSdk.rpc.Server("https://soroban-testnet.stellar.org");
const NET = StellarSdk.Networks.TESTNET;
const CONTRACT = "CCLPUEJJLXTDZ4T6INMG5Z262QHRHUSB4UCGAV6I2SGPOPQGRICQIDAT";
const loadKey = (a) => StellarSdk.Keypair.fromSecret(
  execFileSync(`${os.homedir()}/.local/bin/stellar`, ["keys", "secret", a], { encoding: "utf8" }).trim().split(/\s+/).pop());
const owner = loadKey("asg-owner"), agent = loadKey("asg-agent");
const i128 = (n) => StellarSdk.nativeToScVal(BigInt(n), { type: "i128" });
const u64 = (n) => StellarSdk.nativeToScVal(n, { type: "u64" });
const call = (fn, args) => StellarSdk.Operation.invokeContractFunction({ contract: CONTRACT, function: fn, args });
async function build(kp, op) {
  const acc = await server.getAccount(kp.publicKey());
  return new StellarSdk.TransactionBuilder(acc, { fee: "1000000", networkPassphrase: NET })
    .addOperation(op).setTimeout(120).build();
}
async function submit(kp, op, label) {
  const tx = await build(kp, op);
  const sim = await server.simulateTransaction(tx);
  if (StellarSdk.rpc.Api.isSimulationError(sim)) throw new Error(`${label}: ${sim.error}`);
  const prepared = StellarSdk.rpc.assembleTransaction(tx, sim).build();
  prepared.sign(kp);
  const sent = await server.sendTransaction(prepared);
  let got = await server.getTransaction(sent.hash);
  for (let i = 0; i < 30 && got.status === "NOT_FOUND"; i++) {
    await new Promise((r) => setTimeout(r, 2000));
    got = await server.getTransaction(sent.hash);
  }
  console.log(label, got.status, sent.hash);
  if (got.status !== "SUCCESS") throw new Error(`${label} ${got.status}`);
  return sent.hash;
}
async function read(kp, op) {
  const sim = await server.simulateTransaction(await build(kp, op));
  if (StellarSdk.rpc.Api.isSimulationError(sim)) throw new Error(sim.error);
  return StellarSdk.scValToNative(sim.result.retval);
}
const plain = (v) => JSON.parse(JSON.stringify(v, (k, x) => (typeof x === "bigint" ? x.toString() : x)));

const policyBefore = plain(await read(owner, call("get_policy", [])));
console.log("policyBefore", policyBefore);
const intent = plain(await read(owner, call("get_intent", [u64(2n)])));
console.log("intent2", intent);
if (intent.status?.[0] !== "Draft") throw new Error("intent #2 not Draft: " + JSON.stringify(intent.status));

const approveTx = await submit(owner, call("approve", [u64(2n)]), "approve-intent2-exact-daily-fill");
const lowerTx = await submit(owner, call("set_caps", [i128(10_000_000), i128(10_000_000)]),
  "owner-lowers-daily-cap-2.5-to-1.0-after-approve");
const policyDrifted = plain(await read(owner, call("get_policy", [])));
const sim = await server.simulateTransaction(await build(agent, call("execute", [u64(2n)])));
const error = StellarSdk.rpc.Api.isSimulationError(sim) ? String(sim.error) : null;
console.log("execute simulation error:", error);
if (!error?.includes("#16")) throw new Error("expected #16, got " + error);
const restoreTx = await submit(owner, call("set_caps", [i128(10_000_000), i128(25_000_000)]),
  "owner-restores-daily-cap-2.5");
const policyAfter = plain(await read(owner, call("get_policy", [])));

const ev = JSON.parse(fs.readFileSync("evidence-testnet.json", "utf8"));
ev.dailyDrift = {
  intentId: "2", amountStroops: "10000000",
  note: "spent_today 1.5 XLM + approved 1.0 XLM = daily cap 2.5 exact at approve; owner then lowered daily cap to 1.0 XLM; execute simulation rejected #16; daily cap restored, intent left Approved (not executed)",
  approveTx, lowerDailyCapTx: lowerTx, restoreDailyCapTx: restoreTx,
  policyBefore, policyDrifted, policyAfter,
  executeSimulation: "rejected #16 PolicyDriftedDailyCapExceeded",
  executeSimulationError: error,
};
ev.rejectedSimulations.policyDriftedDailyCapExceeded = "rejected #16 PolicyDriftedDailyCapExceeded";
ev.rejectedSimulationErrors.policyDriftedDailyCapExceeded = error;
fs.writeFileSync("evidence-testnet.json", JSON.stringify(ev, null, 2) + "\n");
console.log("evidence updated");
