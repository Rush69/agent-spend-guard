#![no_std]
//! IntentLock — Policy-Recheck Escrow: exact-approval payment guardrail
//! for AI agents on Stellar (Soroban).
//!
//! Flow (mirrors a human-approved agent workflow):
//!   1. Owner funds this contract (escrow) and sets policy:
//!      agent address, per-tx cap, daily cap, recipient allowlist, expiry.
//!   2. Agent *proposes* a payment intent -> status Draft (NOT PAID).
//!      Proposal alone can never move funds.
//!   3. Owner approves the exact intent id -> status Approved. Approval
//!      snapshots the current `policy_version` and per-tx cap into the
//!      intent, so a later policy change is detectable and auditable.
//!   4. Agent executes that exact intent once -> native XLM transfer,
//!      status Executed. Replay is rejected. Caps/allowlist/expiry/pause
//!      are re-checked at execution time, not only at proposal time.
//!      If policy drifted after approval (version mismatch) and the
//!      drifted policy now blocks the payment, execute fails with a
//!      typed `PolicyDrifted*` error instead of a generic cap error:
//!      stale approvals cannot outrun a policy change (TOCTOU defense).

use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, token, Address, BytesN,
    Env,
};

/// Agent proposed a Draft intent (NOT PAID).
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IntentDraft {
    #[topic]
    pub intent_id: u64,
    pub amount: i128,
}

/// Owner approved an exact intent; carries the policy snapshot.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IntentApproved {
    #[topic]
    pub intent_id: u64,
    pub approved_policy_version: u32,
    pub approved_per_tx_cap: i128,
}

/// Intent executed exactly once under the current policy version.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IntentExecuted {
    #[topic]
    pub intent_id: u64,
    pub amount: i128,
    pub policy_version: u32,
}

/// Owner changed policy; version bumped (no-op writes do not emit).
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PolicyChanged {
    #[topic]
    pub version: u32,
    pub per_tx_cap: i128,
    pub daily_cap: i128,
    pub paused: bool,
}

/// Execute blocked because policy drifted after approval. Emitted before
/// returning the typed error; visible in simulation diagnostics (a
/// failed tx does not persist events, so the error code + snapshots are
/// the durable audit trail).
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PolicyDriftBlocked {
    #[topic]
    pub intent_id: u64,
    pub approved_policy_version: u32,
    pub current_policy_version: u32,
    pub error_code: u32,
}

/// Owner withdrew escrow back to themselves (recovery path; works
/// even while paused / after expiry so funds can never lock forever).
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EscrowWithdrawn {
    #[topic]
    pub owner: Address,
    pub amount: i128,
    pub remaining: i128,
}

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    Paused = 3,
    Expired = 4,
    RecipientNotAllowed = 5,
    AmountInvalid = 6,
    PerTxCapExceeded = 7,
    DailyCapExceeded = 8,
    IntentNotFound = 9,
    IntentNotDraft = 10,
    IntentNotApproved = 11,
    AlreadyExecuted = 12,
    // Policy changed after approval and the new policy blocks execution.
    PolicyDriftedCapExceeded = 13,
    PolicyDriftedAllowlistRemoved = 14,
    PolicyDriftedPaused = 15,
    PolicyDriftedDailyCapExceeded = 16,
    InsufficientEscrow = 17,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Status {
    Draft,
    Approved,
    Executed,
    Revoked,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Intent {
    pub recipient: Address,
    pub amount: i128,
    pub memo_hash: BytesN<32>,
    pub status: Status,
    pub created_ledger: u32,
    /// Policy version snapshot at approval time (0 while Draft).
    pub approved_policy_version: u32,
    /// Per-tx cap snapshot at approval time, stroops (0 while Draft).
    pub approved_per_tx_cap: i128,
}

/// Read-only policy snapshot for UIs / auditors (single simulate call).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Policy {
    pub version: u32,
    pub per_tx_cap: i128,
    pub daily_cap: i128,
    pub paused: bool,
    pub expiry_ledger: u32,
    pub spent_today: i128,
}

#[contracttype]
#[derive(Clone)]
enum DataKey {
    Owner,
    Agent,
    Token,
    PerTxCap,
    DailyCap,
    ExpiryLedger,
    Paused,
    PolicyVersion,
    NextIntent,
    Intent(u64),
    Allowed(Address),
    SpentDay(u64), // UTC day index -> stroops spent
}

/// TTL maintenance (I-02): every state-changing entry point extends
/// instance + touched persistent entries when their remaining TTL
/// drops below the threshold, out to ~29 days of ledgers. Without
/// this, Soroban archives instance/persistent entries over time.
const TTL_THRESHOLD: u32 = 50_000;
const TTL_EXTEND_TO: u32 = 250_000;

#[contract]
pub struct SpendGuard;

#[contractimpl]
impl SpendGuard {
    /// Atomic deploy-time initialization (Soroban constructor): the
    /// deployer sets owner/agent/policy in the create-contract tx, so
    /// there is no uninitialized window and no owner signature is
    /// needed to *configure* the contract (owner auth still gates
    /// approve/policy changes, agent auth gates propose/execute).
    /// `token` is the native-asset SAC. Policy starts at v1; the
    /// initial allowlisted recipient bumps it to v2. If
    /// `initial_amount > 0`, intent #0 is seeded as a Draft
    /// (NOT PAID) to `recipient` — used for wallet-popup proof
    /// deployments where owner == agent == the user's wallet.
    pub fn __constructor(
        env: Env,
        owner: Address,
        agent: Address,
        token: Address,
        per_tx_cap: i128,
        daily_cap: i128,
        expiry_ledger: u32,
        recipient: Address,
        initial_amount: i128,
        memo_hash: BytesN<32>,
    ) {
        if per_tx_cap <= 0 || daily_cap < per_tx_cap {
            panic!("invalid caps");
        }
        if initial_amount < 0 || initial_amount > per_tx_cap || initial_amount > daily_cap {
            panic!("invalid initial amount");
        }
        let s = env.storage().instance();
        s.set(&DataKey::Owner, &owner);
        s.set(&DataKey::Agent, &agent);
        s.set(&DataKey::Token, &token);
        s.set(&DataKey::PerTxCap, &per_tx_cap);
        s.set(&DataKey::DailyCap, &daily_cap);
        s.set(&DataKey::ExpiryLedger, &expiry_ledger);
        s.set(&DataKey::Paused, &false);
        s.set(&DataKey::PolicyVersion, &1u32);
        s.set(&DataKey::NextIntent, &0u64);
        env.storage()
            .persistent()
            .set(&DataKey::Allowed(recipient.clone()), &true);
        Self::bump_policy_version(&env); // allowlist add: v1 -> v2
        if initial_amount > 0 {
            let intent = Intent {
                recipient: recipient.clone(),
                amount: initial_amount,
                memo_hash,
                status: Status::Draft,
                created_ledger: env.ledger().sequence(),
                approved_policy_version: 0,
                approved_per_tx_cap: 0,
            };
            env.storage()
                .persistent()
                .set(&DataKey::Intent(0u64), &intent);
            s.set(&DataKey::NextIntent, &1u64);
            IntentDraft { intent_id: 0, amount: initial_amount }.publish(&env);
            Self::extend_persistent(&env, &DataKey::Intent(0u64));
        }
        Self::extend_persistent(&env, &DataKey::Allowed(recipient));
        Self::extend_instance(&env);
    }

    pub fn set_recipient(env: Env, recipient: Address, allowed: bool) -> Result<(), Error> {
        Self::owner(&env)?.require_auth();
        let key = DataKey::Allowed(recipient);
        let current: bool = env.storage().persistent().get(&key).unwrap_or(false);
        if current != allowed {
            env.storage().persistent().set(&key, &allowed);
            Self::bump_policy_version(&env);
        }
        Self::extend_persistent(&env, &key);
        Self::extend_instance(&env);
        Ok(())
    }

    /// Owner updates caps. Approved intents are re-checked against the
    /// new caps at execute time (TOCTOU defense); a real change bumps
    /// `policy_version`, a no-op write does not.
    pub fn set_caps(env: Env, per_tx_cap: i128, daily_cap: i128) -> Result<(), Error> {
        Self::owner(&env)?.require_auth();
        if per_tx_cap <= 0 || daily_cap < per_tx_cap {
            return Err(Error::AmountInvalid);
        }
        let s = env.storage().instance();
        let old_per_tx: i128 = s.get(&DataKey::PerTxCap).unwrap_or(0);
        let old_daily: i128 = s.get(&DataKey::DailyCap).unwrap_or(0);
        if old_per_tx != per_tx_cap || old_daily != daily_cap {
            s.set(&DataKey::PerTxCap, &per_tx_cap);
            s.set(&DataKey::DailyCap, &daily_cap);
            Self::bump_policy_version(&env);
        }
        Self::extend_instance(&env);
        Ok(())
    }

    pub fn set_paused(env: Env, paused: bool) -> Result<(), Error> {
        Self::owner(&env)?.require_auth();
        let s = env.storage().instance();
        let current: bool = s.get(&DataKey::Paused).unwrap_or(false);
        if current != paused {
            s.set(&DataKey::Paused, &paused);
            Self::bump_policy_version(&env);
        }
        Self::extend_instance(&env);
        Ok(())
    }

    /// Owner updates the policy expiry ledger (recovery/extension
    /// path so an expired policy is never a permanent lock).
    pub fn set_expiry(env: Env, expiry_ledger: u32) -> Result<(), Error> {
        Self::owner(&env)?.require_auth();
        let s = env.storage().instance();
        let old: u32 = s.get(&DataKey::ExpiryLedger).unwrap_or(0);
        if old != expiry_ledger {
            s.set(&DataKey::ExpiryLedger, &expiry_ledger);
            Self::bump_policy_version(&env);
        }
        Self::extend_instance(&env);
        Ok(())
    }

    /// Owner withdraws `amount` stroops of escrow back to themselves.
    /// Deliberately NOT gated by pause/expiry/caps: this is the
    /// recovery path that guarantees escrow can never lock forever
    /// (I-01). Agent cannot call it (owner auth).
    pub fn withdraw(env: Env, amount: i128) -> Result<i128, Error> {
        let owner = Self::owner(&env)?;
        owner.require_auth();
        if amount <= 0 {
            return Err(Error::AmountInvalid);
        }
        let balance = Self::balance(env.clone())?;
        if amount > balance {
            return Err(Error::InsufficientEscrow);
        }
        let token_id: Address = env.storage().instance().get(&DataKey::Token).unwrap();
        token::Client::new(&env, &token_id).transfer(
            &env.current_contract_address(),
            &owner,
            &amount,
        );
        let remaining = balance - amount;
        EscrowWithdrawn { owner, amount, remaining }.publish(&env);
        Self::extend_instance(&env);
        Ok(remaining)
    }

    /// Owner sweeps the entire escrow balance back to themselves.
    pub fn sweep(env: Env) -> Result<i128, Error> {
        let balance = Self::balance(env.clone())?;
        if balance <= 0 {
            // Still owner-gated even when empty.
            Self::owner(&env)?.require_auth();
            return Ok(0);
        }
        Self::withdraw(env, balance)
    }

    /// Agent proposes a payment. Creates a Draft; moves no funds.
    pub fn propose(
        env: Env,
        recipient: Address,
        amount: i128,
        memo_hash: BytesN<32>,
    ) -> Result<u64, Error> {
        Self::agent(&env)?.require_auth();
        Self::check_policy(&env, &recipient, amount, false)?;
        let s = env.storage().instance();
        let id: u64 = s.get(&DataKey::NextIntent).unwrap_or(0);
        let intent = Intent {
            recipient,
            amount,
            memo_hash,
            status: Status::Draft,
            created_ledger: env.ledger().sequence(),
            approved_policy_version: 0,
            approved_per_tx_cap: 0,
        };
        env.storage().persistent().set(&DataKey::Intent(id), &intent);
        s.set(&DataKey::NextIntent, &(id + 1));
        IntentDraft { intent_id: id, amount }.publish(&env);
        Self::extend_persistent(&env, &DataKey::Intent(id));
        Self::extend_instance(&env);
        Ok(id)
    }

    /// Owner approves one exact intent id. Vague approval does not exist
    /// here. Snapshots policy version + per-tx cap for drift detection.
    pub fn approve(env: Env, intent_id: u64) -> Result<(), Error> {
        Self::owner(&env)?.require_auth();
        let mut intent = Self::intent(&env, intent_id)?;
        if intent.status == Status::Executed {
            return Err(Error::AlreadyExecuted);
        }
        if intent.status != Status::Draft {
            return Err(Error::IntentNotDraft);
        }
        // I-03: approval itself must satisfy *current* policy, so the
        // snapshot can never bless an intent that already violates
        // caps/allowlist/pause/expiry/daily at approval time. Plain
        // (non-drift) error codes: nothing has drifted yet.
        Self::check_policy(&env, &intent.recipient, intent.amount, false)?;
        let s = env.storage().instance();
        intent.status = Status::Approved;
        intent.approved_policy_version = s.get(&DataKey::PolicyVersion).unwrap_or(1);
        intent.approved_per_tx_cap = s.get(&DataKey::PerTxCap).unwrap_or(0);
        env.storage()
            .persistent()
            .set(&DataKey::Intent(intent_id), &intent);
        IntentApproved {
            intent_id,
            approved_policy_version: intent.approved_policy_version,
            approved_per_tx_cap: intent.approved_per_tx_cap,
        }
        .publish(&env);
        Self::extend_persistent(&env, &DataKey::Intent(intent_id));
        Self::extend_instance(&env);
        Ok(())
    }

    pub fn revoke(env: Env, intent_id: u64) -> Result<(), Error> {
        Self::owner(&env)?.require_auth();
        let mut intent = Self::intent(&env, intent_id)?;
        if intent.status == Status::Executed {
            return Err(Error::AlreadyExecuted);
        }
        intent.status = Status::Revoked;
        env.storage()
            .persistent()
            .set(&DataKey::Intent(intent_id), &intent);
        Self::extend_persistent(&env, &DataKey::Intent(intent_id));
        Self::extend_instance(&env);
        Ok(())
    }

    /// Agent executes an approved intent exactly once. Policy is
    /// re-checked against *current* policy; if policy drifted since
    /// approval and now blocks payment, the error is a typed
    /// `PolicyDrifted*` variant so UIs can render an audit diff
    /// (approved version/cap vs current version/cap).
    pub fn execute(env: Env, intent_id: u64) -> Result<(), Error> {
        Self::agent(&env)?.require_auth();
        let mut intent = Self::intent(&env, intent_id)?;
        if intent.status == Status::Executed {
            return Err(Error::AlreadyExecuted);
        }
        if intent.status != Status::Approved {
            return Err(Error::IntentNotApproved);
        }
        let current_version: u32 = env
            .storage()
            .instance()
            .get(&DataKey::PolicyVersion)
            .unwrap_or(1);
        let drifted = current_version != intent.approved_policy_version;
        if let Err(e) = Self::check_policy(&env, &intent.recipient, intent.amount, drifted) {
            if drifted {
                // Visible in simulation diagnostics; a failed tx does not
                // persist events, so the typed error code is the durable
                // evidence and the diff is rebuilt from the snapshots.
                PolicyDriftBlocked {
                    intent_id,
                    approved_policy_version: intent.approved_policy_version,
                    current_policy_version: current_version,
                    error_code: e as u32,
                }
                .publish(&env);
            }
            return Err(e);
        }
        // Mark executed before the external transfer (replay guard).
        intent.status = Status::Executed;
        env.storage()
            .persistent()
            .set(&DataKey::Intent(intent_id), &intent);
        let day = env.ledger().timestamp() / 86_400;
        let spent: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::SpentDay(day))
            .unwrap_or(0);
        env.storage()
            .persistent()
            .set(&DataKey::SpentDay(day), &(spent + intent.amount));
        let token_id: Address = env.storage().instance().get(&DataKey::Token).unwrap();
        token::Client::new(&env, &token_id).transfer(
            &env.current_contract_address(),
            &intent.recipient,
            &intent.amount,
        );
        IntentExecuted {
            intent_id,
            amount: intent.amount,
            policy_version: current_version,
        }
        .publish(&env);
        Self::extend_persistent(&env, &DataKey::Intent(intent_id));
        Self::extend_persistent(&env, &DataKey::SpentDay(day));
        Self::extend_instance(&env);
        Ok(())
    }

    pub fn get_intent(env: Env, intent_id: u64) -> Result<Intent, Error> {
        Self::intent(&env, intent_id)
    }

    pub fn policy_version(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::PolicyVersion)
            .unwrap_or(0)
    }

    pub fn get_policy(env: Env) -> Result<Policy, Error> {
        let s = env.storage().instance();
        if !s.has(&DataKey::Owner) {
            return Err(Error::NotInitialized);
        }
        Ok(Policy {
            version: s.get(&DataKey::PolicyVersion).unwrap_or(1),
            per_tx_cap: s.get(&DataKey::PerTxCap).unwrap_or(0),
            daily_cap: s.get(&DataKey::DailyCap).unwrap_or(0),
            paused: s.get(&DataKey::Paused).unwrap_or(false),
            expiry_ledger: s.get(&DataKey::ExpiryLedger).unwrap_or(0),
            spent_today: Self::spent_today(env),
        })
    }

    pub fn is_allowed(env: Env, recipient: Address) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::Allowed(recipient))
            .unwrap_or(false)
    }

    pub fn spent_today(env: Env) -> i128 {
        let day = env.ledger().timestamp() / 86_400;
        env.storage()
            .persistent()
            .get(&DataKey::SpentDay(day))
            .unwrap_or(0)
    }

    pub fn balance(env: Env) -> Result<i128, Error> {
        let token_id: Address = env
            .storage()
            .instance()
            .get(&DataKey::Token)
            .ok_or(Error::NotInitialized)?;
        Ok(token::Client::new(&env, &token_id).balance(&env.current_contract_address()))
    }

    // --- internal ---
    fn extend_instance(env: &Env) {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
    }
    fn extend_persistent(env: &Env, key: &DataKey) {
        env.storage().persistent().extend_ttl(key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }
    fn owner(env: &Env) -> Result<Address, Error> {
        env.storage()
            .instance()
            .get(&DataKey::Owner)
            .ok_or(Error::NotInitialized)
    }
    fn agent(env: &Env) -> Result<Address, Error> {
        env.storage()
            .instance()
            .get(&DataKey::Agent)
            .ok_or(Error::NotInitialized)
    }
    fn intent(env: &Env, id: u64) -> Result<Intent, Error> {
        env.storage()
            .persistent()
            .get(&DataKey::Intent(id))
            .ok_or(Error::IntentNotFound)
    }
    fn bump_policy_version(env: &Env) -> u32 {
        let s = env.storage().instance();
        let next: u32 = s.get::<_, u32>(&DataKey::PolicyVersion).unwrap_or(1) + 1;
        s.set(&DataKey::PolicyVersion, &next);
        PolicyChanged {
            version: next,
            per_tx_cap: s.get::<_, i128>(&DataKey::PerTxCap).unwrap_or(0),
            daily_cap: s.get::<_, i128>(&DataKey::DailyCap).unwrap_or(0),
            paused: s.get::<_, bool>(&DataKey::Paused).unwrap_or(false),
        }
        .publish(env);
        next
    }
    /// `drifted` = policy version differs from the approval snapshot.
    /// Blocking failures then report as typed PolicyDrifted* errors.
    fn check_policy(
        env: &Env,
        recipient: &Address,
        amount: i128,
        drifted: bool,
    ) -> Result<(), Error> {
        let s = env.storage().instance();
        if s.get::<_, bool>(&DataKey::Paused).unwrap_or(false) {
            return Err(if drifted {
                Error::PolicyDriftedPaused
            } else {
                Error::Paused
            });
        }
        let expiry: u32 = s.get(&DataKey::ExpiryLedger).unwrap_or(0);
        if env.ledger().sequence() > expiry {
            return Err(Error::Expired);
        }
        if amount <= 0 {
            return Err(Error::AmountInvalid);
        }
        let per_tx: i128 = s.get(&DataKey::PerTxCap).unwrap_or(0);
        if amount > per_tx {
            return Err(if drifted {
                Error::PolicyDriftedCapExceeded
            } else {
                Error::PerTxCapExceeded
            });
        }
        let allowed: bool = env
            .storage()
            .persistent()
            .get(&DataKey::Allowed(recipient.clone()))
            .unwrap_or(false);
        if !allowed {
            return Err(if drifted {
                Error::PolicyDriftedAllowlistRemoved
            } else {
                Error::RecipientNotAllowed
            });
        }
        let daily: i128 = s.get(&DataKey::DailyCap).unwrap_or(0);
        if Self::spent_today(env.clone()) + amount > daily {
            return Err(if drifted {
                Error::PolicyDriftedDailyCapExceeded
            } else {
                Error::DailyCapExceeded
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use soroban_sdk::testutils::storage::{Instance as _, Persistent as _};
    use soroban_sdk::testutils::{Address as _, Events, Ledger};
    use soroban_sdk::{token, Env};

    const XLM: i128 = 10_000_000;

    fn setup() -> (Env, SpendGuardClient<'static>, Address, Address, Address, Address) {
        let env = Env::default();
        env.mock_all_auths();
        env.ledger().set_sequence_number(100);
        env.ledger().set_timestamp(1_800_000_000);
        let owner = Address::generate(&env);
        let agent = Address::generate(&env);
        let recipient = Address::generate(&env);
        let sac = env.register_stellar_asset_contract_v2(owner.clone());
        let token_id = sac.address();
        token::StellarAssetClient::new(&env, &token_id).mint(&owner, &1_000_000_000);
        let cid = env.register(
            SpendGuard,
            SpendGuardArgs::__constructor(
                &owner, &agent, &token_id, &XLM, &25_000_000, &1_000_000,
                &recipient, &0, &BytesN::from_array(&env, &[0; 32]),
            ),
        );
        let client = SpendGuardClient::new(&env, &cid);
        // Fund escrow with 100 XLM (stroops).
        token::Client::new(&env, &token_id).transfer(&owner, &cid, &1_000_000_000);
        (env, client, owner, agent, recipient, token_id)
    }

    fn hash(env: &Env, b: u8) -> BytesN<32> {
        BytesN::from_array(env, &[b; 32])
    }

    #[test]
    fn draft_approve_execute_once_replay_rejected() {
        let (env, client, _o, _a, recipient, token_id) = setup();
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 7));
        assert_eq!(client.try_execute(&id), Err(Ok(Error::IntentNotApproved)));
        client.approve(&id);
        client.execute(&id);
        assert_eq!(token::Client::new(&env, &token_id).balance(&recipient), 5_000_000);
        assert_eq!(client.try_execute(&id), Err(Ok(Error::AlreadyExecuted)));
        assert_eq!(client.spent_today(), 5_000_000);
    }

    #[test]
    fn draft_is_not_paid_balances_unchanged() {
        let (env, client, _o, _a, recipient, token_id) = setup();
        let escrow_before = client.balance();
        let id = client.propose(&recipient, &XLM, &hash(&env, 21));
        assert_eq!(client.get_intent(&id).status, Status::Draft);
        assert_eq!(client.balance(), escrow_before);
        assert_eq!(token::Client::new(&env, &token_id).balance(&recipient), 0);
        assert_eq!(client.spent_today(), 0);
    }

    #[test]
    fn caps_allowlist_pause_enforced_at_propose() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let stranger = Address::generate(&env);
        assert_eq!(
            client.try_propose(&stranger, &1_000_000, &hash(&env, 1)),
            Err(Ok(Error::RecipientNotAllowed))
        );
        assert_eq!(
            client.try_propose(&recipient, &20_000_000, &hash(&env, 1)),
            Err(Ok(Error::PerTxCapExceeded))
        );
        client.set_paused(&true);
        assert_eq!(
            client.try_propose(&recipient, &1_000_000, &hash(&env, 1)),
            Err(Ok(Error::Paused))
        );
    }

    #[test]
    fn policy_version_starts_at_one_and_bumps_only_on_change() {
        let (env, client, _o, _a, recipient, _t) = setup();
        // init v1, allowlist add in setup bumped to v2.
        assert_eq!(client.policy_version(), 2);
        client.set_caps(&XLM, &25_000_000); // no-op write
        assert_eq!(client.policy_version(), 2);
        client.set_paused(&false); // no-op
        assert_eq!(client.policy_version(), 2);
        client.set_recipient(&recipient, &true); // no-op
        assert_eq!(client.policy_version(), 2);
        client.set_caps(&4_000_000, &25_000_000);
        assert_eq!(client.policy_version(), 3);
        client.set_paused(&true);
        assert_eq!(client.policy_version(), 4);
        client.set_recipient(&recipient, &false);
        assert_eq!(client.policy_version(), 5);
        let _ = env;
    }

    #[test]
    fn approve_snapshots_policy_version_and_cap() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let id = client.propose(&recipient, &XLM, &hash(&env, 22));
        let draft = client.get_intent(&id);
        assert_eq!(draft.approved_policy_version, 0);
        assert_eq!(draft.approved_per_tx_cap, 0);
        client.approve(&id);
        let approved = client.get_intent(&id);
        assert_eq!(approved.approved_policy_version, client.policy_version());
        assert_eq!(approved.approved_per_tx_cap, XLM);
    }

    #[test]
    fn toctou_cap_lowered_after_approve_typed_drift_error() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let id = client.propose(&recipient, &XLM, &hash(&env, 2));
        client.approve(&id);
        client.set_caps(&4_000_000, &25_000_000); // 1.0 -> 0.4 XLM after approval
        assert_eq!(
            client.try_execute(&id),
            Err(Ok(Error::PolicyDriftedCapExceeded))
        );
        // Intent stays Approved (not consumed) while blocked.
        assert_eq!(client.get_intent(&id).status, Status::Approved);
        client.set_caps(&XLM, &25_000_000);
        client.execute(&id); // policy restored: executes despite version drift
    }

    #[test]
    fn toctou_pause_after_approve_typed_drift_error() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 23));
        client.approve(&id);
        client.set_paused(&true);
        assert_eq!(client.try_execute(&id), Err(Ok(Error::PolicyDriftedPaused)));
        client.set_paused(&false);
        client.execute(&id);
    }

    #[test]
    fn toctou_allowlist_revoked_after_approve_typed_drift_error() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 24));
        client.approve(&id);
        client.set_recipient(&recipient, &false);
        assert_eq!(
            client.try_execute(&id),
            Err(Ok(Error::PolicyDriftedAllowlistRemoved))
        );
        client.set_recipient(&recipient, &true);
        client.execute(&id);
    }

    #[test]
    fn toctou_daily_cap_lowered_after_approve_typed_drift_error() {
        let (env, client, _o, _a, recipient, _t) = setup();
        // Spend 2.0 of 2.5 daily first.
        for _ in 0..2 {
            let id = client.propose(&recipient, &XLM, &hash(&env, 25));
            client.approve(&id);
            client.execute(&id);
        }
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 25));
        client.approve(&id);
        // Owner lowers daily cap to exactly what is already spent.
        client.set_caps(&XLM, &20_000_000);
        assert_eq!(
            client.try_execute(&id),
            Err(Ok(Error::PolicyDriftedDailyCapExceeded))
        );
    }

    #[test]
    fn cap_raised_after_approve_execute_still_ok() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let id = client.propose(&recipient, &XLM, &hash(&env, 26));
        client.approve(&id);
        client.set_caps(&20_000_000, &50_000_000); // looser policy, still drift
        client.execute(&id);
        assert_eq!(client.get_intent(&id).status, Status::Executed);
    }

    #[test]
    fn approve_blocked_when_policy_violated_plain_errors() {
        // I-03: approve re-checks current policy with plain codes.
        let (env, client, _o, _a, recipient, _t) = setup();
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 27));
        client.set_paused(&true);
        assert_eq!(client.try_approve(&id), Err(Ok(Error::Paused)));
        assert_eq!(client.get_intent(&id).status, Status::Draft);
        client.set_paused(&false);
        client.approve(&id);
        assert_eq!(client.get_intent(&id).status, Status::Approved);
    }

    #[test]
    fn approve_rejected_after_cap_lowered_or_allowlist_removed() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let id = client.propose(&recipient, &XLM, &hash(&env, 41));
        client.set_caps(&4_000_000, &25_000_000);
        assert_eq!(client.try_approve(&id), Err(Ok(Error::PerTxCapExceeded)));
        client.set_caps(&XLM, &25_000_000);
        client.set_recipient(&recipient, &false);
        assert_eq!(client.try_approve(&id), Err(Ok(Error::RecipientNotAllowed)));
        client.set_recipient(&recipient, &true);
        client.approve(&id);
    }

    #[test]
    fn withdraw_partial_and_sweep_owner_only() {
        let (env, client, owner, _a, _r, token_id) = setup();
        let owner_before = token::Client::new(&env, &token_id).balance(&owner);
        assert_eq!(client.balance(), 1_000_000_000);
        let remaining = client.withdraw(&400_000_000);
        assert_eq!(remaining, 600_000_000);
        assert_eq!(client.balance(), 600_000_000);
        assert_eq!(
            token::Client::new(&env, &token_id).balance(&owner),
            owner_before + 400_000_000
        );
        assert_eq!(client.sweep(), 0);
        assert_eq!(client.balance(), 0);
        assert_eq!(client.sweep(), 0); // empty sweep is a no-op
    }

    #[test]
    fn withdraw_invalid_amounts_and_unauthorized() {
        let (env, client, _o, _a, _r, _t) = setup();
        assert_eq!(client.try_withdraw(&0), Err(Ok(Error::AmountInvalid)));
        assert_eq!(client.try_withdraw(&-1), Err(Ok(Error::AmountInvalid)));
        assert_eq!(
            client.try_withdraw(&1_000_000_001),
            Err(Ok(Error::InsufficientEscrow))
        );
        env.set_auths(&[]);
        assert!(client.try_withdraw(&1).is_err());
        assert!(client.try_sweep().is_err());
        assert!(client.try_set_expiry(&2_000_000).is_err());
    }

    #[test]
    fn withdraw_recovers_escrow_after_expiry_and_pause() {
        let (env, client, owner, _a, recipient, token_id) = setup();
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 42));
        client.approve(&id);
        env.ledger().set_sequence_number(1_000_001); // past expiry
        client.set_paused(&true);
        assert_eq!(client.try_execute(&id), Err(Ok(Error::PolicyDriftedPaused)));
        // Recovery path ignores pause/expiry: escrow never locks.
        let owner_before = token::Client::new(&env, &token_id).balance(&owner);
        assert_eq!(client.sweep(), 0);
        assert_eq!(client.balance(), 0);
        assert_eq!(
            token::Client::new(&env, &token_id).balance(&owner),
            owner_before + 1_000_000_000
        );
    }

    #[test]
    fn set_expiry_extends_policy_and_bumps_version() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 43));
        client.approve(&id);
        env.ledger().set_sequence_number(1_000_001);
        assert_eq!(client.try_execute(&id), Err(Ok(Error::Expired)));
        let v = client.policy_version();
        client.set_expiry(&2_000_000);
        assert_eq!(client.policy_version(), v + 1);
        assert_eq!(client.get_policy().expiry_ledger, 2_000_000);
        client.set_expiry(&2_000_000); // no-op: no bump
        assert_eq!(client.policy_version(), v + 1);
        // Policy restored (drifted version, satisfied policy): executes.
        client.execute(&id);
    }

    #[test]
    fn ttl_extended_on_instance_and_persistent_entries() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 44));
        client.approve(&id);
        let cid = client.address.clone();
        env.as_contract(&cid, || {
            assert!(env.storage().instance().get_ttl() >= TTL_EXTEND_TO - 1);
            assert!(
                env.storage().persistent().get_ttl(&DataKey::Intent(id))
                    >= TTL_EXTEND_TO - 1
            );
            assert!(
                env.storage()
                    .persistent()
                    .get_ttl(&DataKey::Allowed(recipient.clone()))
                    >= TTL_EXTEND_TO - 1
            );
        });
    }

    #[test]
    fn boundary_amounts_and_daily_cap() {
        let (env, client, _o, _a, recipient, _t) = setup();
        assert_eq!(client.try_propose(&recipient, &0, &hash(&env, 4)), Err(Ok(Error::AmountInvalid)));
        assert_eq!(client.try_propose(&recipient, &-1, &hash(&env, 4)), Err(Ok(Error::AmountInvalid)));
        // cap + 1 stroop rejected, exact cap accepted
        assert_eq!(client.try_propose(&recipient, &(XLM + 1), &hash(&env, 4)), Err(Ok(Error::PerTxCapExceeded)));
        for _ in 0..2 {
            let id = client.propose(&recipient, &XLM, &hash(&env, 4));
            client.approve(&id);
            client.execute(&id);
        }
        assert_eq!(client.spent_today(), 20_000_000);
        assert_eq!(client.try_propose(&recipient, &XLM, &hash(&env, 4)), Err(Ok(Error::DailyCapExceeded)));
        // remaining 0.5 exactly fits; 0.5 + 1 stroop does not
        assert_eq!(client.try_propose(&recipient, &5_000_001, &hash(&env, 4)), Err(Ok(Error::DailyCapExceeded)));
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 4));
        client.approve(&id);
        client.execute(&id);
        assert_eq!(client.spent_today(), 25_000_000);
    }

    #[test]
    fn daily_cap_resets_at_utc_day_boundary() {
        let (env, client, _o, _a, recipient, _t) = setup();
        for _ in 0..2 {
            let id = client.propose(&recipient, &XLM, &hash(&env, 28));
            client.approve(&id);
            client.execute(&id);
        }
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 28));
        client.approve(&id);
        client.execute(&id);
        assert_eq!(client.spent_today(), 25_000_000);
        assert_eq!(
            client.try_propose(&recipient, &1, &hash(&env, 28)),
            Err(Ok(Error::DailyCapExceeded))
        );
        // One second before UTC midnight: still the same day.
        let day_start = (1_800_000_000u64 / 86_400) * 86_400;
        env.ledger().set_timestamp(day_start + 86_399);
        assert_eq!(client.spent_today(), 25_000_000);
        // Exactly at the boundary: new UTC day, counter resets.
        env.ledger().set_timestamp(day_start + 86_400);
        assert_eq!(client.spent_today(), 0);
        let id2 = client.propose(&recipient, &XLM, &hash(&env, 28));
        client.approve(&id2);
        client.execute(&id2);
        assert_eq!(client.spent_today(), XLM);
    }

    #[test]
    fn expiry_exact_ledger_ok_one_past_expired() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 29));
        client.approve(&id);
        env.ledger().set_sequence_number(1_000_000); // exactly expiry ledger
        client.execute(&id);
        let id2 = client.propose(&recipient, &5_000_000, &hash(&env, 29));
        client.approve(&id2);
        env.ledger().set_sequence_number(1_000_001); // one past
        assert_eq!(client.try_execute(&id2), Err(Ok(Error::Expired)));
        assert_eq!(
            client.try_propose(&recipient, &5_000_000, &hash(&env, 29)),
            Err(Ok(Error::Expired))
        );
    }

    #[test]
    fn expiry_revoked_unknown_and_double_approve() {
        let (env, client, _o, _a, recipient, _t) = setup();
        assert_eq!(client.try_execute(&999), Err(Ok(Error::IntentNotFound)));
        assert_eq!(client.try_approve(&999), Err(Ok(Error::IntentNotFound)));
        assert_eq!(client.try_get_intent(&999), Err(Ok(Error::IntentNotFound)));
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 5));
        client.approve(&id);
        assert_eq!(client.try_approve(&id), Err(Ok(Error::IntentNotDraft)));
        client.revoke(&id);
        assert_eq!(client.try_execute(&id), Err(Ok(Error::IntentNotApproved)));
        assert_eq!(client.try_approve(&id), Err(Ok(Error::IntentNotDraft)));
    }

    #[test]
    fn double_execute_pays_exactly_once() {
        let (env, client, _o, _a, recipient, token_id) = setup();
        let id = client.propose(&recipient, &XLM, &hash(&env, 30));
        client.approve(&id);
        client.execute(&id);
        assert_eq!(client.try_execute(&id), Err(Ok(Error::AlreadyExecuted)));
        assert_eq!(client.try_approve(&id), Err(Ok(Error::AlreadyExecuted)));
        assert_eq!(client.try_revoke(&id), Err(Ok(Error::AlreadyExecuted)));
        assert_eq!(token::Client::new(&env, &token_id).balance(&recipient), XLM);
    }

    #[test]
    fn unauthorized_caller_rejected() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 6));
        env.set_auths(&[]); // no signatures at all
        assert!(client.try_propose(&recipient, &1_000_000, &hash(&env, 6)).is_err());
        assert!(client.try_set_paused(&true).is_err());
        assert!(client.try_set_caps(&XLM, &25_000_000).is_err());
        assert!(client.try_set_recipient(&recipient, &false).is_err());
        assert!(client.try_approve(&id).is_err());
        assert!(client.try_revoke(&id).is_err());
        assert!(client.try_execute(&id).is_err());
    }

    #[test]
    fn approve_requires_owner_auth_execute_requires_agent_auth() {
        let (env, client, owner, agent, recipient, _t) = setup();
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 31));
        // Propose recorded the agent's auth, not the owner's.
        let auths = env.auths();
        assert!(auths.iter().any(|(addr, _)| *addr == agent));
        client.approve(&id);
        let auths = env.auths();
        assert!(auths.iter().any(|(addr, _)| *addr == owner));
        client.execute(&id);
        let auths = env.auths();
        assert!(auths.iter().any(|(addr, _)| *addr == agent));
    }

    #[test]
    fn constructor_seeds_draft_intent() {
        // Seeded initial intent: Draft #0, NOT PAID, policy v2.
        let env = Env::default();
        env.mock_all_auths();
        env.ledger().set_sequence_number(100);
        env.ledger().set_timestamp(1_800_000_000);
        let owner = Address::generate(&env);
        let recipient = Address::generate(&env);
        let sac = env.register_stellar_asset_contract_v2(owner.clone());
        let token_id = sac.address();
        let cid = env.register(
            SpendGuard,
            SpendGuardArgs::__constructor(
                &owner, &owner, &token_id, &XLM, &25_000_000, &1_000_000,
                &recipient, &5_000_000, &hash(&env, 9),
            ),
        );
        let client = SpendGuardClient::new(&env, &cid);
        assert_eq!(client.policy_version(), 2);
        let intent = client.get_intent(&0);
        assert_eq!(intent.status, Status::Draft);
        assert_eq!(intent.amount, 5_000_000);
        assert_eq!(intent.recipient, recipient);
        assert!(client.is_allowed(&recipient));
    }

    #[test]
    #[should_panic]
    fn constructor_invalid_caps_panic() {
        let env = Env::default();
        env.mock_all_auths();
        let owner = Address::generate(&env);
        let recipient = Address::generate(&env);
        let sac = env.register_stellar_asset_contract_v2(owner.clone());
        let token_id = sac.address();
        env.register(
            SpendGuard,
            SpendGuardArgs::__constructor(
                &owner, &owner, &token_id, &0, &25_000_000, &1_000_000,
                &recipient, &0, &hash(&env, 9),
            ),
        );
    }

    #[test]
    fn set_caps_invalid_values_rejected_and_version_unchanged() {
        let (_env, client, _o, _a, _r, _t) = setup();
        let v = client.policy_version();
        assert_eq!(client.try_set_caps(&0, &25_000_000), Err(Ok(Error::AmountInvalid)));
        assert_eq!(client.try_set_caps(&-5, &25_000_000), Err(Ok(Error::AmountInvalid)));
        assert_eq!(client.try_set_caps(&XLM, &(XLM - 1)), Err(Ok(Error::AmountInvalid)));
        assert_eq!(client.policy_version(), v);
        assert_eq!(client.get_policy().per_tx_cap, XLM);
    }

    #[test]
    fn multiple_intents_independent() {
        let (env, client, _o, _a, recipient, token_id) = setup();
        let id1 = client.propose(&recipient, &3_000_000, &hash(&env, 32));
        let id2 = client.propose(&recipient, &4_000_000, &hash(&env, 33));
        assert_ne!(id1, id2);
        client.approve(&id2);
        // Approving id2 does not approve id1.
        assert_eq!(client.try_execute(&id1), Err(Ok(Error::IntentNotApproved)));
        client.execute(&id2);
        assert_eq!(token::Client::new(&env, &token_id).balance(&recipient), 4_000_000);
        client.revoke(&id1);
        assert_eq!(client.get_intent(&id1).status, Status::Revoked);
    }

    #[test]
    fn get_policy_snapshot_reflects_state() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let id = client.propose(&recipient, &5_000_000, &hash(&env, 34));
        client.approve(&id);
        client.execute(&id);
        let p = client.get_policy();
        assert_eq!(p.per_tx_cap, XLM);
        assert_eq!(p.daily_cap, 25_000_000);
        assert!(!p.paused);
        assert_eq!(p.expiry_ledger, 1_000_000);
        assert_eq!(p.spent_today, 5_000_000);
        assert_eq!(p.version, client.policy_version());
        assert!(client.is_allowed(&recipient));
        assert!(!client.is_allowed(&Address::generate(&env)));
    }

    #[test]
    fn policy_change_emits_event() {
        let (env, client, _o, _a, _r, _t) = setup();
        client.set_caps(&4_000_000, &25_000_000);
        let events = env.events().all();
        assert!(!events.events().is_empty());
    }
}
