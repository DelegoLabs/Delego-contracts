use soroban_sdk::{contracttype, Address, BytesN, Env, Vec};

use super::errors::PermissionError;

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AccountCircuitBreakerStatus {
    Normal,
    Frozen,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EpochConfig {
    pub current_epoch: u32,
    pub epoch_started_ledger: u32,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssetAllowance {
    pub token_contract: Address,
    pub spending_limit_stroops: i128,
    pub spent_stroops: i128,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MultiAssetDelegation {
    pub agent: Address,
    pub allowances: Vec<AssetAllowance>,
    pub expiry_ledger: u32,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DelegationState {
    pub owner: Address,
    pub agent: Address,
    /// Ed25519 public key bound to this delegation's agent.
    pub agent_pubkey: BytesN<32>,
    pub is_paused: bool,
    pub epoch_config: EpochConfig,
    pub allowances: Vec<AssetAllowance>,
    pub expires_at: u32,
    pub status: DelegationStatus,
    /// Next nonce expected on a spend authorization. Incremented on every
    /// successful spend so the same authorization cannot be replayed.
    pub nonce: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DelegationStatus {
    Active,
    Expired,
}

impl DelegationState {
    pub fn new(env: &Env, owner: Address, agent: Address, agent_pubkey: BytesN<32>) -> Self {
        DelegationState {
            owner,
            agent,
            agent_pubkey,
            is_paused: false,
            epoch_config: EpochConfig {
                current_epoch: 0,
                epoch_started_ledger: env.ledger().sequence(),
            },
            allowances: Vec::new(env),
            expires_at: u32::MAX,
            status: DelegationStatus::Active,
            nonce: 0,
        }
    }

    /// A delegation is expired if its status was marked Expired or its expiry ledger has passed.
    pub fn is_expired(&self, now: u32) -> bool {
        self.status == DelegationStatus::Expired || self.expires_at < now
    }

    pub fn increment_epoch(&mut self, env: &Env) -> Result<(), PermissionError> {
        self.epoch_config.current_epoch = self
            .epoch_config
            .current_epoch
            .checked_add(1)
            .ok_or(PermissionError::StaleEpoch)?;
        self.epoch_config.epoch_started_ledger = env.ledger().sequence();
        Ok(())
    }

    pub fn add_allowance(
        &mut self,
        env: &Env,
        token_contract: Address,
        spending_limit_stroops: i128,
    ) {
        let mut idx = self.allowances.len();
        let mut i = 0;
        while i < self.allowances.len() {
            let a = self.allowances.get(i).unwrap();
            if a.token_contract == token_contract {
                idx = i;
                break;
            }
            i += 1;
        }
        let record = AssetAllowance {
            token_contract,
            spending_limit_stroops,
            spent_stroops: 0,
        };
        if idx < self.allowances.len() {
            self.allowances.set(idx, record);
        } else {
            self.allowances.push_back(record);
        }
        let _ = env;
    }

    pub fn find_allowance_idx(&self, token_contract: &Address) -> Option<u32> {
        let mut i = 0;
        while i < self.allowances.len() {
            let a = self.allowances.get(i).unwrap();
            if &a.token_contract == token_contract {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    /// Records a spend against the matching asset allowance.
    ///
    /// Rejects non-positive amounts with [`PermissionError::InvalidAmount`] and
    /// uses checked arithmetic so a full `i128` allowance can never overflow
    /// into a negative (and therefore apparently unlimited) balance: an
    /// overflowing `spent_stroops + amount` is reported as
    /// [`PermissionError::ExceedsAllowance`].
    pub fn record_spend(
        &mut self,
        token_contract: &Address,
        amount: i128,
    ) -> Result<(), PermissionError> {
        if amount <= 0 {
            return Err(PermissionError::InvalidAmount);
        }
        let idx = match self.find_allowance_idx(token_contract) {
            Some(i) => i,
            None => return Err(PermissionError::AssetNotAuthorized),
        };
        let mut record = self.allowances.get(idx).unwrap();
        let new_spent = record
            .spent_stroops
            .checked_add(amount)
            .ok_or(PermissionError::ExceedsAllowance)?;
        if new_spent > record.spending_limit_stroops {
            return Err(PermissionError::ExceedsAllowance);
        }
        record.spent_stroops = new_spent;
        self.allowances.set(idx, record);
        Ok(())
    }
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccountCircuitBreaker {
    pub delegator: Address,
    pub status: AccountCircuitBreakerStatus,
    pub frozen_epoch: u32,
    pub frozen_at: u32,
}
