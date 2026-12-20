#![no_std]
//! IntentLock — Policy-Recheck Escrow (AgentSpendGuard) — exact-approval payment guardrail for AI agents on Stellar.
//!
//! Flow (mirrors a human-approved agent workflow):
//!   1. Owner funds this contract (escrow) and sets policy:
//!      agent address, per-tx cap, daily cap, recipient allowlist, expiry.
//!   2. Agent *proposes* a payment intent -> status Draft (NOT PAID).
//!      Proposal alone can never move funds.
//!   3. Owner approves the exact intent id -> status Approved.
//!   4. Agent executes that exact intent once -> native XLM transfer,
//!      status Executed. Replay is rejected. Caps/allowlist/expiry/pause
//!      are re-checked at execution time, not only at proposal time.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, token, Address, BytesN, Env,
};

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
    NextIntent,
    Intent(u64),
    Allowed(Address),
    SpentDay(u64), // day index -> stroops spent
}

#[contract]
pub struct SpendGuard;

#[contractimpl]
impl SpendGuard {
    /// Initialize once. `token` is the native-asset SAC on the target network.
    pub fn init(
        env: Env,
        owner: Address,
        agent: Address,
        token: Address,
        per_tx_cap: i128,
        daily_cap: i128,
        expiry_ledger: u32,
    ) -> Result<(), Error> {
        if env.storage().instance().has(&DataKey::Owner) {
            return Err(Error::AlreadyInitialized);
        }
        if per_tx_cap <= 0 || daily_cap < per_tx_cap {
            return Err(Error::AmountInvalid);
        }
        owner.require_auth();
        let s = env.storage().instance();
        s.set(&DataKey::Owner, &owner);
        s.set(&DataKey::Agent, &agent);
        s.set(&DataKey::Token, &token);
        s.set(&DataKey::PerTxCap, &per_tx_cap);
        s.set(&DataKey::DailyCap, &daily_cap);
        s.set(&DataKey::ExpiryLedger, &expiry_ledger);
        s.set(&DataKey::Paused, &false);
        s.set(&DataKey::NextIntent, &0u64);
        Ok(())
    }

    pub fn set_recipient(env: Env, recipient: Address, allowed: bool) -> Result<(), Error> {
        Self::owner(&env)?.require_auth();
        env.storage()
            .persistent()
            .set(&DataKey::Allowed(recipient), &allowed);
        Ok(())
    }

    /// Owner updates caps. Approved intents are re-checked against the
    /// new caps at execute time (TOCTOU defense).
    pub fn set_caps(env: Env, per_tx_cap: i128, daily_cap: i128) -> Result<(), Error> {
        Self::owner(&env)?.require_auth();
        if per_tx_cap <= 0 || daily_cap < per_tx_cap {
            return Err(Error::AmountInvalid);
        }
        let s = env.storage().instance();
        s.set(&DataKey::PerTxCap, &per_tx_cap);
        s.set(&DataKey::DailyCap, &daily_cap);
        Ok(())
    }

    pub fn set_paused(env: Env, paused: bool) -> Result<(), Error> {
        Self::owner(&env)?.require_auth();
        env.storage().instance().set(&DataKey::Paused, &paused);
        Ok(())
    }

    /// Agent proposes a payment. Creates a Draft; moves no funds.
    pub fn propose(
        env: Env,
        recipient: Address,
        amount: i128,
        memo_hash: BytesN<32>,
    ) -> Result<u64, Error> {
        Self::agent(&env)?.require_auth();
        Self::check_policy(&env, &recipient, amount)?;
        let s = env.storage().instance();
        let id: u64 = s.get(&DataKey::NextIntent).unwrap_or(0);
        let intent = Intent {
            recipient,
            amount,
            memo_hash,
            status: Status::Draft,
            created_ledger: env.ledger().sequence(),
        };
        env.storage().persistent().set(&DataKey::Intent(id), &intent);
        s.set(&DataKey::NextIntent, &(id + 1));
        Ok(id)
    }

    /// Owner approves one exact intent id. Vague approval does not exist here.
    pub fn approve(env: Env, intent_id: u64) -> Result<(), Error> {
        Self::owner(&env)?.require_auth();
        let mut intent = Self::intent(&env, intent_id)?;
        if intent.status == Status::Executed {
            return Err(Error::AlreadyExecuted);
        }
        if intent.status != Status::Draft {
            return Err(Error::IntentNotDraft);
        }
        intent.status = Status::Approved;
        env.storage()
            .persistent()
            .set(&DataKey::Intent(intent_id), &intent);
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
        Ok(())
    }

    /// Agent executes an approved intent exactly once.
    pub fn execute(env: Env, intent_id: u64) -> Result<(), Error> {
        Self::agent(&env)?.require_auth();
        let mut intent = Self::intent(&env, intent_id)?;
        if intent.status == Status::Executed {
            return Err(Error::AlreadyExecuted);
        }
        if intent.status != Status::Approved {
            return Err(Error::IntentNotApproved);
        }
        // Re-check policy at execution time (allowlist/caps may have changed).
        Self::check_policy(&env, &intent.recipient, intent.amount)?;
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
        Ok(())
    }

    pub fn get_intent(env: Env, intent_id: u64) -> Result<Intent, Error> {
        Self::intent(&env, intent_id)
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
    fn check_policy(env: &Env, recipient: &Address, amount: i128) -> Result<(), Error> {
        let s = env.storage().instance();
        if s.get::<_, bool>(&DataKey::Paused).unwrap_or(false) {
            return Err(Error::Paused);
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
            return Err(Error::PerTxCapExceeded);
        }
        let allowed: bool = env
            .storage()
            .persistent()
            .get(&DataKey::Allowed(recipient.clone()))
            .unwrap_or(false);
        if !allowed {
            return Err(Error::RecipientNotAllowed);
        }
        let daily: i128 = s.get(&DataKey::DailyCap).unwrap_or(0);
        if Self::spent_today(env.clone()) + amount > daily {
            return Err(Error::DailyCapExceeded);
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use soroban_sdk::testutils::{Address as _, Ledger};
    use soroban_sdk::{token, Env};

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
        let cid = env.register(SpendGuard, ());
        let client = SpendGuardClient::new(&env, &cid);
        client.init(&owner, &agent, &token_id, &10_000_000, &25_000_000, &1_000_000);
        client.set_recipient(&recipient, &true);
        // Fund escrow with 100 XLM (stroops).
        token::Client::new(&env, &token_id).transfer(&owner, &cid, &1_000_000_000);
        (env, client, owner, agent, recipient, token_id)
    }

    #[test]
    fn draft_approve_execute_once_replay_rejected() {
        let (env, client, _o, _a, recipient, token_id) = setup();
        let hash = BytesN::from_array(&env, &[7u8; 32]);
        let id = client.propose(&recipient, &5_000_000, &hash);
        // Execute before approval must fail.
        assert_eq!(
            client.try_execute(&id),
            Err(Ok(Error::IntentNotApproved))
        );
        client.approve(&id);
        client.execute(&id);
        assert_eq!(
            token::Client::new(&env, &token_id).balance(&recipient),
            5_000_000
        );
        // Replay rejected.
        assert_eq!(client.try_execute(&id), Err(Ok(Error::AlreadyExecuted)));
        assert_eq!(client.spent_today(), 5_000_000);
    }

    #[test]
    fn caps_allowlist_pause_enforced() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let hash = BytesN::from_array(&env, &[1u8; 32]);
        let stranger = Address::generate(&env);
        assert_eq!(
            client.try_propose(&stranger, &1_000_000, &hash),
            Err(Ok(Error::RecipientNotAllowed))
        );
        assert_eq!(
            client.try_propose(&recipient, &20_000_000, &hash),
            Err(Ok(Error::PerTxCapExceeded))
        );
        client.set_paused(&true);
        assert_eq!(
            client.try_propose(&recipient, &1_000_000, &hash),
            Err(Ok(Error::Paused))
        );
    }

    #[test]
    fn toctou_cap_lowered_after_approve_blocks_execute() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let hash = BytesN::from_array(&env, &[2u8; 32]);
        let id = client.propose(&recipient, &10_000_000, &hash); // exactly 1 XLM cap
        client.approve(&id);
        client.set_caps(&4_000_000, &25_000_000); // owner lowers cap to 0.4
        assert_eq!(client.try_execute(&id), Err(Ok(Error::PerTxCapExceeded)));
        client.set_caps(&10_000_000, &25_000_000);
        client.execute(&id); // succeeds once policy restored
    }

    #[test]
    fn toctou_pause_and_allowlist_removal_after_approve_block_execute() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let hash = BytesN::from_array(&env, &[3u8; 32]);
        let id = client.propose(&recipient, &5_000_000, &hash);
        client.approve(&id);
        client.set_paused(&true);
        assert_eq!(client.try_execute(&id), Err(Ok(Error::Paused)));
        client.set_paused(&false);
        client.set_recipient(&recipient, &false);
        assert_eq!(client.try_execute(&id), Err(Ok(Error::RecipientNotAllowed)));
        client.set_recipient(&recipient, &true);
        client.execute(&id);
    }

    #[test]
    fn boundary_amounts_and_daily_cap() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let hash = BytesN::from_array(&env, &[4u8; 32]);
        assert_eq!(client.try_propose(&recipient, &0, &hash), Err(Ok(Error::AmountInvalid)));
        assert_eq!(client.try_propose(&recipient, &-1, &hash), Err(Ok(Error::AmountInvalid)));
        // cap + 1 stroop
        assert_eq!(client.try_propose(&recipient, &10_000_001, &hash), Err(Ok(Error::PerTxCapExceeded)));
        // exact cap twice = 2.0 of 2.5 daily, third exact cap exceeds daily
        for _ in 0..2 {
            let id = client.propose(&recipient, &10_000_000, &hash);
            client.approve(&id);
            client.execute(&id);
        }
        assert_eq!(client.spent_today(), 20_000_000);
        assert_eq!(client.try_propose(&recipient, &10_000_000, &hash), Err(Ok(Error::DailyCapExceeded)));
        // remaining 0.5 exactly fits
        let id = client.propose(&recipient, &5_000_000, &hash);
        client.approve(&id);
        client.execute(&id);
        assert_eq!(client.spent_today(), 25_000_000);
    }

    #[test]
    fn expiry_revoked_unknown_and_double_approve() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let hash = BytesN::from_array(&env, &[5u8; 32]);
        assert_eq!(client.try_execute(&999), Err(Ok(Error::IntentNotFound)));
        let id = client.propose(&recipient, &5_000_000, &hash);
        client.approve(&id);
        assert_eq!(client.try_approve(&id), Err(Ok(Error::IntentNotDraft)));
        client.revoke(&id);
        assert_eq!(client.try_execute(&id), Err(Ok(Error::IntentNotApproved)));
        let id2 = client.propose(&recipient, &5_000_000, &hash);
        client.approve(&id2);
        env.ledger().set_sequence_number(1_000_001); // past expiry
        assert_eq!(client.try_execute(&id2), Err(Ok(Error::Expired)));
    }

    #[test]
    fn unauthorized_caller_rejected() {
        let (env, client, _o, _a, recipient, _t) = setup();
        let hash = BytesN::from_array(&env, &[6u8; 32]);
        env.set_auths(&[]); // no signatures at all
        assert!(client.try_propose(&recipient, &1_000_000, &hash).is_err());
        assert!(client.try_set_paused(&true).is_err());
        assert!(client.try_approve(&0).is_err());
    }
}
