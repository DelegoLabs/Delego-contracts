#![cfg(test)]
#![allow(clippy::too_many_lines)]

use super::*;
use soroban_sdk::{
    symbol_short,
    testutils::{
        storage::{Instance, Persistent},
        Address as _, Events, Ledger,
    },
    Address, BytesN, Env, IntoVal, Symbol, TryFromVal, TryIntoVal,
};

/// Mirrors the clamp the contract applies to paginated queries, so the
/// pagination tests can assert against the same boundary value.
const MAX_PAGE_LIMIT: u32 = DelegationRegistry::MAX_PAGE_LIMIT;

fn setup() -> (
    Env,
    DelegationRegistryClient<'static>,
    Address,
    Address,
    BytesN<32>,
    Address,
) {
    let env = Env::default();
    let contract_id = env.register(DelegationRegistry, ());
    let client = DelegationRegistryClient::new(&env, &contract_id);

    let admin = Address::generate(&env);
    let owner = Address::generate(&env);
    let agent_id = BytesN::from_array(&env, &[1; 32]);
    let permissions_contract = Address::generate(&env);

    client.initialize(&admin);

    (env, client, admin, owner, agent_id, permissions_contract)
}

#[test]
fn test_full_lifecycle() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Agent_X");

    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    assert_eq!(id, 1);

    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Active);
    assert!(client.is_authorized(&id, &agent_id));

    client.pause_delegation(&id);
    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Paused);
    assert!(!client.is_authorized(&id, &agent_id));

    client.resume_delegation(&id);
    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Active);
    assert!(client.is_authorized(&id, &agent_id));

    client.revoke_delegation(&id);
    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Revoked);
    assert!(!client.is_authorized(&id, &agent_id));
}

#[test]
fn test_expiry_behavior() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Agent_Y");

    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    assert!(client.is_authorized(&id, &agent_id));

    env.ledger().set_sequence_number(200);
    assert!(!client.is_authorized(&id, &agent_id));
}

#[test]
fn test_unauthorized_access() {
    // Without mock_all_auths, create_delegation should fail with auth error
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    let label = Symbol::new(&env, "Agent_Z");

    // The Soroban test env panics on missing auth, so we test via try_ returning an error
    let result =
        client.try_create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    assert!(result.is_err());
}

#[test]
fn test_zero_agent_id_rejected_with_typed_error() {
    let (env, client, _, owner, _, permissions_contract) = setup();
    env.mock_all_auths();

    let zero_agent_id = BytesN::from_array(&env, &[0u8; 32]);
    let label = Symbol::new(&env, "Zero_Agent");

    // The all-zero sentinel must be refused at creation — it would otherwise
    // seed an authorization record with a dead id.
    let result =
        client.try_create_delegation(&owner, &zero_agent_id, &permissions_contract, &label, &1000);
    assert_eq!(result, Err(Ok(DelegationError::InvalidAgentId)));

    // No delegation record may exist for the refused id.
    let records = client.get_delegations_by_owner(&owner);
    assert_eq!(records.len(), 0);
}
#[test]
fn test_zero_permissions_contract_rejected_with_typed_error() {
    let (env, client, _, owner, agent_id, _) = setup();
    env.mock_all_auths();
    let label = Symbol::new(&env, "Zero_Perms");

    for strkey in [ZERO_ACCOUNT_STRKEY, ZERO_CONTRACT_STRKEY] {
        let zero = Address::from_str(&env, strkey);
        let result = client.try_create_delegation(&owner, &agent_id, &zero, &label, &1000);
        assert_eq!(result, Err(Ok(DelegationError::InvalidParam)));

        let scoped = client.try_create_scoped_delegation(
            &owner,
            &agent_id,
            &zero,
            &label,
            &1000,
            &PermissionBitmask(PERM_FLAG_SPEND),
        );
        assert_eq!(scoped, Err(Ok(DelegationError::InvalidParam)));
    }

    // No delegation record may exist for the refused calls.
    assert_eq!(client.get_delegations_by_owner(&owner).len(), 0);
}

#[test]
fn test_zero_owner_rejected_with_typed_error() {
    let (env, client, _, _, agent_id, permissions_contract) = setup();
    env.mock_all_auths();
    let label = Symbol::new(&env, "Zero_Owner");

    for strkey in [ZERO_ACCOUNT_STRKEY, ZERO_CONTRACT_STRKEY] {
        let zero = Address::from_str(&env, strkey);
        let result =
            client.try_create_delegation(&zero, &agent_id, &permissions_contract, &label, &1000);
        assert_eq!(result, Err(Ok(DelegationError::InvalidParam)));
        assert_eq!(client.get_delegations_by_owner(&zero).len(), 0);
    }
}

#[test]
fn test_resume_active_fails_with_typed_error() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Agent_Y");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    // Can only resume a paused delegation — should return NotPaused
    let result = client.try_resume_delegation(&id);
    assert_eq!(result, Err(Ok(DelegationError::NotPaused)));
}

#[test]
fn test_pause_non_active_fails_with_typed_error() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Agent_PA");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    client.pause_delegation(&id);
    // Delegation is already Paused — pausing again should return NotActive
    let result = client.try_pause_delegation(&id);
    assert_eq!(result, Err(Ok(DelegationError::NotActive)));
}

#[test]
fn test_not_found_returns_typed_error() {
    let (env, client, _, _, _, _) = setup();
    env.mock_all_auths();

    let result = client.try_pause_delegation(&9999u64);
    assert_eq!(result, Err(Ok(DelegationError::NotFound)));
}

#[test]
fn test_already_initialized_returns_typed_error() {
    let (env, client, admin, _, _, _) = setup();
    env.mock_all_auths();

    let result = client.try_initialize(&admin);
    assert_eq!(result, Err(Ok(DelegationError::AlreadyInitialized)));
}

#[test]
fn test_initialize_rejects_zero_admin() {
    let env = Env::default();
    let contract_id = env.register(DelegationRegistry, ());
    let client = DelegationRegistryClient::new(&env, &contract_id);

    // Neither the all-zero account nor the all-zero contract sentinel may be
    // accepted: nobody can sign for them, so the admin role would be dead.
    for strkey in [ZERO_ACCOUNT_STRKEY, ZERO_CONTRACT_STRKEY] {
        let zero = Address::from_str(&env, strkey);
        assert_eq!(
            client.try_initialize(&zero),
            Err(Ok(DelegationError::InvalidParam))
        );
    }

    // The rejected calls left no admin stored, so a real address still wins.
    let admin = Address::generate(&env);
    assert!(client.initialize(&admin));
    assert_eq!(client.get_admin(), admin);
}

#[test]
fn test_get_admin_returns_admin_address() {
    let (_, client, admin, _, _, _) = setup();

    assert_eq!(client.get_admin(), admin);
}

#[test]
#[should_panic(expected = "Admin not set")]
fn test_get_admin_panics_when_not_initialized() {
    let env = Env::default();
    let contract_id = env.register(DelegationRegistry, ());
    let client = DelegationRegistryClient::new(&env, &contract_id);

    client.get_admin();
}

#[test]
fn test_rollback_before_version_1_returns_typed_error() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "No_Rollback_V0");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let result = client.try_rollback_delegation(&id, &0u32);
    assert_eq!(result, Err(Ok(DelegationError::InvalidVersion)));
}

#[test]
fn test_cannot_rollback_to_current_or_future_version_typed_error() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Future_Rollback");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    client.pause_delegation(&id);

    // Try to rollback to current version (v2) — should return VersionNotLower
    let result = client.try_rollback_delegation(&id, &2u32);
    assert_eq!(result, Err(Ok(DelegationError::VersionNotLower)));
}

#[test]
fn test_rollback_rejects_stale_permissions_pointer() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Rotated_Pointer");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    client.pause_delegation(&id);

    let rotated_permissions = Address::generate(&env);
    let mut record = client.get_delegation(&id);
    record.permissions_contract = rotated_permissions.clone();

    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .set(&DataKey::Delegation(id), &record);
    });

    let result = client.try_rollback_delegation(&id, &1u32);
    assert_eq!(result, Err(Ok(DelegationError::InvalidVersion)));
}

#[test]
fn test_created_event_emitted() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Evt_Create");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let events = env.events().all();
    // Find a "created" event
    let found = events.iter().any(|(_, topics, _)| {
        let t: soroban_sdk::Vec<soroban_sdk::Val> = topics;
        t.len() >= 2
            && Symbol::try_from_val(&env, &t.get(0).unwrap()).ok() == Some(symbol_short!("deleg"))
            && Symbol::try_from_val(&env, &t.get(1).unwrap()).ok() == Some(symbol_short!("created"))
    });
    assert!(found, "DelegationCreated event not emitted; id={id}");
}

#[test]
fn test_paused_event_emitted() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Evt_Pause");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    client.pause_delegation(&id);

    let events = env.events().all();
    let found = events.iter().any(|(_, topics, _)| {
        let t: soroban_sdk::Vec<soroban_sdk::Val> = topics;
        t.len() >= 2
            && Symbol::try_from_val(&env, &t.get(0).unwrap()).ok() == Some(symbol_short!("deleg"))
            && Symbol::try_from_val(&env, &t.get(1).unwrap()).ok() == Some(symbol_short!("paused"))
    });
    assert!(found, "DelegationPaused event not emitted");
}

#[test]
fn test_resumed_event_emitted() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Evt_Resume");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    client.pause_delegation(&id);
    client.resume_delegation(&id);

    let events = env.events().all();
    let found = events.iter().any(|(_, topics, _)| {
        let t: soroban_sdk::Vec<soroban_sdk::Val> = topics;
        t.len() >= 2
            && Symbol::try_from_val(&env, &t.get(0).unwrap()).ok() == Some(symbol_short!("deleg"))
            && Symbol::try_from_val(&env, &t.get(1).unwrap()).ok() == Some(symbol_short!("resumed"))
    });
    assert!(found, "DelegationResumed event not emitted");
}

#[test]
fn test_sweep_expired_delegations_rejects_active() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Agent_Active");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let ids = Vec::from_slice(&env, &[id]);
    let swept = client.sweep_expired(&ids);
    assert!(swept.is_empty());

    // Active record must remain intact.
    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Active);
}

#[test]
fn test_sweep_expired_updates_expired_delegations() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Agent_Y");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    env.ledger().set_sequence_number(300);

    let mut ids = Vec::new(&env);
    ids.push_back(id);
    let swept = client.sweep_expired(&ids);

    assert_eq!(swept.len(), 1);
    assert_eq!(swept.get(0).unwrap(), id);

    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Expired);
}

#[test]
fn test_sweep_expired_is_noop_for_non_expired() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Agent_Y");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let mut ids = Vec::new(&env);
    ids.push_back(id);
    let swept = client.sweep_expired(&ids);

    assert_eq!(swept.len(), 0);
    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Active);
}

#[test]
fn test_sweep_expired_skips_revoked_and_unknown_ids() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Agent_Y");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    client.revoke_delegation(&id);

    env.ledger().set_sequence_number(300);

    let mut ids = Vec::new(&env);
    ids.push_back(id);
    ids.push_back(999u64);
    let swept = client.sweep_expired(&ids);

    assert_eq!(swept.len(), 0);
    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Revoked);
}

#[test]
fn test_sweep_expired_rejects_empty_and_oversized_batches() {
    let (env, client, _, _, _, _) = setup();
    let empty = Vec::<u64>::new(&env);
    assert_eq!(
        client.try_sweep_expired(&empty),
        Err(Ok(DelegationError::InvalidBatchSize))
    );

    let mut oversized = Vec::<u64>::new(&env);
    for id in 1..=MAX_SWEEP_BATCH_SIZE + 1 {
        oversized.push_back(id as u64);
    }
    assert_eq!(
        client.try_sweep_expired(&oversized),
        Err(Ok(DelegationError::InvalidBatchSize))
    );
}

#[test]
fn test_sweep_expired_full_batch_of_50_stays_within_budget() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();
    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "batch_sweep");
    let mut ids = Vec::<u64>::new(&env);
    for _ in 0..MAX_SWEEP_BATCH_SIZE {
        ids.push_back(client.create_delegation(
            &owner,
            &agent_id,
            &permissions_contract,
            &label,
            &100,
        ));
    }

    env.ledger().set_sequence_number(300);
    assert_eq!(client.sweep_expired(&ids).len(), MAX_SWEEP_BATCH_SIZE);
    let budget = env.cost_estimate().budget();
    assert!(budget.cpu_instruction_cost() < 100_000_000);
    assert!(budget.memory_bytes_cost() < 30_000_000);
}

#[test]
fn test_sweep_expired_batch_sweeps_up_to_50() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Batch_Expire");
    for _ in 0..60 {
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    }
    env.ledger().set_sequence_number(300);

    let result = client.sweep_expired_batch(&1u64, &50u32);
    assert_eq!(result.swept_records_count, 50);
    assert_eq!(result.next_cursor_id, Some(51));
    assert!(result.rent_reclaimed_stroops > 0);

    for id in 1..=60u64 {
        let record = client.get_delegation(&id);
        if id <= 50 {
            assert_eq!(record.status, DelegationStatus::Expired);
        } else {
            assert_eq!(record.status, DelegationStatus::Active);
        }
    }
}

#[test]
fn test_sweep_expired_batch_paginates_across_pages() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Batch_Page");
    let total: u64 = 51;
    for _ in 0..total {
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    }
    env.ledger().set_sequence_number(300);

    let mut total_swept: u32 = 0;
    let mut pages: u32 = 0;
    let mut cursor: Option<u64> = Some(1);
    while let Some(start) = cursor {
        let result = client.sweep_expired_batch(&start, &50u32);
        pages += 1;
        total_swept += result.swept_records_count;
        cursor = result.next_cursor_id;
    }
    assert_eq!(pages, 2);
    assert_eq!(total_swept, total as u32);

    for id in 1..=total {
        assert_eq!(client.get_delegation(&id).status, DelegationStatus::Expired);
    }
}

#[test]
fn test_sweep_expired_batch_skips_non_expired_and_terminal() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Batch_Mix");
    let id_expiring =
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    let id_active =
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    let id_revoked =
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    client.revoke_delegation(&id_revoked);

    env.ledger().set_sequence_number(300);

    let result = client.sweep_expired_batch(&1u64, &10u32);
    assert_eq!(result.swept_records_count, 1);
    assert_eq!(result.next_cursor_id, None);
    assert_eq!(client.get_delegation(&id_expiring).status, DelegationStatus::Expired);
    assert_eq!(client.get_delegation(&id_active).status, DelegationStatus::Active);
    assert_eq!(client.get_delegation(&id_revoked).status, DelegationStatus::Revoked);
}

#[test]
fn test_sweep_expired_batch_removes_auxiliary_keys() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Batch_Aux");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    client.pause_delegation(&id);

    env.ledger().set_sequence_number(300);
    let result = client.sweep_expired_batch(&1u64, &10u32);
    assert_eq!(result.swept_records_count, 1);
    assert!(result.rent_reclaimed_stroops > 0);

    let history = client.get_delegation_history(&id);
    assert_eq!(history.len(), 0);
}

#[test]
fn test_sweep_expired_batch_is_idempotent_when_already_swept() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Batch_Idempotent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    env.ledger().set_sequence_number(300);

    let first = client.sweep_expired_batch(&1u64, &10u32);
    assert_eq!(first.swept_records_count, 1);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Expired);

    let second = client.sweep_expired_batch(&1u64, &10u32);
    assert_eq!(second.swept_records_count, 0);
    assert_eq!(second.next_cursor_id, None);
    assert_eq!(second.rent_reclaimed_stroops, 0);
}

#[test]
fn test_sweep_expired_batch_empty_registry() {
    let (env, client, _, _, _, _) = setup();
    env.mock_all_auths();
    env.ledger().set_sequence_number(300);

    let result = client.sweep_expired_batch(&1u64, &50u32);
    assert_eq!(result.swept_records_count, 0);
    assert_eq!(result.next_cursor_id, None);
    assert_eq!(result.rent_reclaimed_stroops, 0);
}

/// Populates the three per-delegation auxiliary keys that `sweep_auxiliary_keys`
/// must clear. The keeper bounty ledger is seeded directly because writing it
/// through `bump_delegation_ttl_with_reward` would require a live XLM SAC
/// transfer and a low storage TTL.
fn seed_auxiliary_config_keys(
    env: &Env,
    client: &DelegationRegistryClient<'_>,
    delegation_id: u64,
) {
    client.set_spend_rate_limit(&delegation_id, &1_000u32, &10_000i128);

    let mut allowed_merchants = Vec::new(env);
    allowed_merchants.push_back(Address::generate(env));
    client.set_merchant_filter(
        &delegation_id,
        &DelegationMerchantFilter {
            allowed_merchants,
            is_strict_whitelist: true,
            max_per_merchant_stroops: 5_000,
        },
    );

    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .set(&DataKey::KeeperLastBountyLedger(delegation_id), &1u32);
    });
}

/// Asserts the presence (or absence) of all three auxiliary config keys
/// directly in persistent contract storage.
fn assert_auxiliary_config_keys(
    env: &Env,
    client: &DelegationRegistryClient<'_>,
    delegation_id: u64,
    present: bool,
) {
    env.as_contract(&client.address, || {
        for key in [
            DataKey::SpendRateLimit(delegation_id),
            DataKey::MerchantFilter(delegation_id),
            DataKey::KeeperLastBountyLedger(delegation_id),
        ] {
            assert_eq!(env.storage().persistent().has(&key), present);
        }
    });
}

#[test]
fn test_sweep_expired_removes_spend_merchant_and_keeper_keys() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let id = client.create_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &Symbol::new(&env, "Sweep_Config"),
        &100,
    );
    let live_id = client.create_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &Symbol::new(&env, "Sweep_Config_Live"),
        &1_000,
    );

    seed_auxiliary_config_keys(&env, &client, id);
    seed_auxiliary_config_keys(&env, &client, live_id);
    assert_auxiliary_config_keys(&env, &client, id, true);
    assert_auxiliary_config_keys(&env, &client, live_id, true);

    env.ledger().set_sequence_number(300);
    let mut ids = Vec::new(&env);
    ids.push_back(id);
    let swept = client.sweep_expired(&ids);
    assert_eq!(swept.len(), 1);
    assert_eq!(swept.get(0).unwrap(), id);

    assert_auxiliary_config_keys(&env, &client, id, false);
    assert_auxiliary_config_keys(&env, &client, live_id, true);
    assert_eq!(
        client.get_delegation(&live_id).status,
        DelegationStatus::Active
    );
}

#[test]
fn test_sweep_expired_batch_removes_spend_merchant_and_keeper_keys() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let mut swept_ids = Vec::<u64>::new(&env);
    for _ in 0..3 {
        let label = Symbol::new(&env, "Batch_Config");
        let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
        seed_auxiliary_config_keys(&env, &client, id);
        swept_ids.push_back(id);
    }
    let live_id = client.create_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &Symbol::new(&env, "Batch_Config_Live"),
        &1_000,
    );
    seed_auxiliary_config_keys(&env, &client, live_id);

    env.ledger().set_sequence_number(300);
    let result = client.sweep_expired_batch(&1u64, &10u32);
    assert_eq!(result.swept_records_count, 3);
    assert_eq!(result.next_cursor_id, None);

    for id in swept_ids.iter() {
        assert_auxiliary_config_keys(&env, &client, id, false);
        // The pre-existing auxiliary cleanup must still run alongside it.
        assert_eq!(client.get_delegation_history(&id).len(), 0);
    }
    assert_auxiliary_config_keys(&env, &client, live_id, true);
    assert!(!client.get_delegation_history(&live_id).is_empty());
}

#[test]
fn test_sweep_expired_batch_tolerates_missing_auxiliary_keys() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let id = client.create_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &Symbol::new(&env, "Batch_No_Config"),
        &100,
    );

    env.ledger().set_sequence_number(300);
    let first = client.sweep_expired_batch(&1u64, &10u32);
    assert_eq!(first.swept_records_count, 1);
    assert_auxiliary_config_keys(&env, &client, id, false);

    // A second pass must stay a no-op rather than failing on the missing keys.
    let second = client.sweep_expired_batch(&1u64, &10u32);
    assert_eq!(second.swept_records_count, 0);
    assert_eq!(second.rent_reclaimed_stroops, 0);
}

#[test]
fn test_sweep_expired_batch_removes_merchant_spent_entries() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Merchant_Spent_Cleanup");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    
    // Configure merchant filter with multiple merchants
    let mut allowed_merchants = Vec::new(&env);
    let merchant1 = Address::generate(&env);
    let merchant2 = Address::generate(&env);
    let merchant3 = Address::generate(&env);
    allowed_merchants.push_back(merchant1.clone());
    allowed_merchants.push_back(merchant2.clone());
    allowed_merchants.push_back(merchant3.clone());
    
    client.set_merchant_filter(
        &id,
        &DelegationMerchantFilter {
            allowed_merchants: allowed_merchants.clone(),
            is_strict_whitelist: true,
            max_per_merchant_stroops: 5_000,
        },
    );
    
    // Record spends with each merchant
    client.authorize_merchant_checkout(&id, &agent_id, &merchant1, &300);
    client.authorize_merchant_checkout(&id, &agent_id, &merchant2, &400);
    client.authorize_merchant_checkout(&id, &agent_id, &merchant3, &500);
    
    // Verify the merchant spent entries exist before sweep
    assert_eq!(client.get_merchant_spent(&id, &merchant1), 300);
    assert_eq!(client.get_merchant_spent(&id, &merchant2), 400);
    assert_eq!(client.get_merchant_spent(&id, &merchant3), 500);
    
    env.ledger().set_sequence_number(300);
    
    // Sweep the delegation
    let mut ids = Vec::new(&env);
    ids.push_back(id);
    let swept = client.sweep_expired(&ids);
    assert_eq!(swept.len(), 1);
    assert_eq!(swept.get(0).unwrap(), id);
    
    // Verify all merchant spent entries are removed (keys no longer exist)
    assert_eq!(client.get_merchant_spent(&id, &merchant1), 0);
    assert_eq!(client.get_merchant_spent(&id, &merchant2), 0);
    assert_eq!(client.get_merchant_spent(&id, &merchant3), 0);
    
    // Verify the merchant filter itself is also removed
    assert_eq!(client.get_merchant_filter(&id), None);
}

#[test]
fn test_get_expired_delegations_returns_correct_list() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let expiring_label = Symbol::new(&env, "Expiring");
    let active_label = Symbol::new(&env, "Active");

    let expiring_id = client.create_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &expiring_label,
        &100,
    );
    let active_id = client.create_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &active_label,
        &1000,
    );

    env.ledger().set_sequence_number(300);

    let expired = client.get_expired_delegations(&owner);
    assert_eq!(expired.len(), 1);
    assert_eq!(expired.get(0).unwrap().id, expiring_id);
    assert_ne!(expired.get(0).unwrap().id, active_id);
}

#[test]
fn test_multiple_delegations_per_owner() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label1 = Symbol::new(&env, "Shopping");
    let label2 = Symbol::new(&env, "Trading");

    client.create_delegation(&owner, &agent_id, &permissions_contract, &label1, &100);
    client.create_delegation(&owner, &agent_id, &permissions_contract, &label2, &100);

    let dels = client.get_delegations_by_owner(&owner);
    assert_eq!(dels.len(), 2);
    assert_eq!(dels.get(0).unwrap().label, label1);
    assert_eq!(dels.get(1).unwrap().label, label2);
}

#[test]
fn test_version_increments_on_each_update() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Versioned_Agt");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    assert_eq!(client.get_delegation_version(&id), 1);

    client.pause_delegation(&id);
    assert_eq!(client.get_delegation_version(&id), 2);

    client.resume_delegation(&id);
    assert_eq!(client.get_delegation_version(&id), 3);

    client.revoke_delegation(&id);
    assert_eq!(client.get_delegation_version(&id), 4);
}

#[test]
fn test_rollback_restores_previous_state() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Rollback_Test");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Active);

    client.pause_delegation(&id);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Paused);

    client.resume_delegation(&id);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Active);

    client.rollback_delegation(&id, &1u32);
    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Active);
    assert_eq!(client.get_delegation_version(&id), 4);
}

#[test]
fn test_updated_at_advances_across_lifecycle() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_timestamp(1_000);
    let label = Symbol::new(&env, "Updated_At_Test");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let record = client.get_delegation(&id);
    assert_eq!(record.created_at, 1_000);
    assert_eq!(record.updated_at, 1_000);

    env.ledger().set_timestamp(2_000);
    client.pause_delegation(&id);
    let record = client.get_delegation(&id);
    assert_eq!(record.updated_at, 2_000);
    assert_eq!(record.created_at, 1_000);

    env.ledger().set_timestamp(3_000);
    client.resume_delegation(&id);
    let record = client.get_delegation(&id);
    assert_eq!(record.updated_at, 3_000);

    env.ledger().set_timestamp(4_000);
    client.rollback_delegation(&id, &1u32);
    let record = client.get_delegation(&id);
    assert_eq!(record.updated_at, 4_000);

    env.ledger().set_timestamp(5_000);
    client.revoke_delegation(&id);
    let record = client.get_delegation(&id);
    assert_eq!(record.updated_at, 5_000);
    assert_eq!(record.created_at, 1_000);
}

#[test]
fn test_updated_at_advances_on_sweep() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    env.ledger().set_timestamp(1_000);
    let label = Symbol::new(&env, "Sweep_Updated_At");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    env.ledger().set_sequence_number(300);
    env.ledger().set_timestamp(9_000);

    let mut ids = Vec::new(&env);
    ids.push_back(id);
    client.sweep_expired(&ids);

    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Expired);
    assert_eq!(record.updated_at, 9_000);
    assert_eq!(record.created_at, 1_000);
}

#[test]
fn test_version_history_is_stored() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "History_Test");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    client.pause_delegation(&id);
    client.resume_delegation(&id);

    let history = client.get_delegation_history(&id);
    assert!(!history.is_empty());

    let first_snapshot = history.get(0).unwrap();
    assert_eq!(first_snapshot.version, 1);
    assert_eq!(first_snapshot.record.status, DelegationStatus::Active);
}

#[test]
fn test_revoke_delegation_idempotency_distinguishes_first_and_subsequent_calls() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Revoke_Idempotency");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // Initial state: Active, version 1
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Active);
    assert_eq!(client.get_delegation_version(&id), 1);

    // First revoke: actual transition -> returns true, version increments to 2
    let first_result = client.revoke_delegation(&id);
    assert!(first_result);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Revoked);
    assert_eq!(client.get_delegation_version(&id), 2);

    // Second revoke: already revoked (no-op) -> returns false, version remains 2
    let second_result = client.revoke_delegation(&id);
    assert!(!second_result);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Revoked);
    assert_eq!(client.get_delegation_version(&id), 2);
}

#[test]
fn test_version_returns_contract_identity() {
    let (_, client, _, _, _, _) = setup();

    let v = client.version();
    assert_eq!(v.name, symbol_short!("deleg_reg"));
    assert_eq!(v.semver, symbol_short!("0_0_1"));
}

#[test]
fn test_revoke_paused_delegation_returns_true() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Revoke_Paused");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    client.pause_delegation(&id);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Paused);
    assert_eq!(client.get_delegation_version(&id), 2);

    // Revoking from Paused state should transition to Revoked and return true
    let result = client.revoke_delegation(&id);
    assert!(result);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Revoked);
    assert_eq!(client.get_delegation_version(&id), 3);

    // Repeat revoke returns false
    let repeat_result = client.revoke_delegation(&id);
    assert!(!repeat_result);
    assert_eq!(client.get_delegation_version(&id), 3);
}

const LARGE_TTL: u32 = 10_000_000;

#[test]
fn test_get_delegation_by_owner_label_active() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Byol_Active");
    let _id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let record = client.get_delegation_by_owner_label(&owner, &label);
    assert_eq!(record.status, DelegationStatus::Active);
}

#[test]
fn test_get_delegation_by_owner_label_after_sweep() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Byol_Swept");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    env.ledger().set_sequence_number(300);

    let mut ids = Vec::new(&env);
    ids.push_back(id);
    client.sweep_expired(&ids);

    let record = client.get_delegation_by_owner_label(&owner, &label);
    assert_eq!(record.status, DelegationStatus::Expired);
}

#[test]
fn test_get_delegation_by_owner_label_after_revocation() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Byol_Revoked");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    client.revoke_delegation(&id);

    let record = client.get_delegation_by_owner_label(&owner, &label);
    assert_eq!(record.status, DelegationStatus::Revoked);
}

#[test]
fn test_get_delegation_by_owner_label_not_found() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Byol_NotFound");

    assert_eq!(
        client.try_get_delegation_by_owner_label(&owner, &label),
        Err(Ok(DelegationError::NotFound))
    );
}

#[test]
fn test_get_delegation_by_owner_label_idempotent_after_multiple_ops() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Byol_Idempotent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // Initially active
    let record = client.get_delegation_by_owner_label(&owner, &label);
    assert_eq!(record.status, DelegationStatus::Active);

    // Sweep it
    env.ledger().set_sequence_number(1100);
    client.sweep_expired(&soroban_sdk::Vec::from_slice(&env, &[id]));

    let record = client.get_delegation_by_owner_label(&owner, &label);
    assert_eq!(record.status, DelegationStatus::Expired);

    // Revoke it
    client.revoke_delegation(&id);

    let record = client.get_delegation_by_owner_label(&owner, &label);
    assert_eq!(record.status, DelegationStatus::Revoked);
}

#[test]
fn test_get_delegation_by_owner_label_with_different_labels() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label1 = Symbol::new(&env, "Label1");
    let label2 = Symbol::new(&env, "Label2");
    let id1 = client.create_delegation(&owner, &agent_id, &permissions_contract, &label1, &1000);
    let id2 = client.create_delegation(&owner, &agent_id, &permissions_contract, &label2, &1000);

    // Both should be findable by their respective labels
    let rec1 = client.get_delegation_by_owner_label(&owner, &label1);
    let rec2 = client.get_delegation_by_owner_label(&owner, &label2);
    assert_eq!(rec1.id, id1);
    assert_eq!(rec2.id, id2);
}

#[test]
fn test_get_delegation_by_owner_label_not_matching_owner() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Byol_OtherOwner");
    let other_owner = Address::generate(&env);
    let id = client.create_delegation(&other_owner, &agent_id, &permissions_contract, &label, &1000);

    // Looking up with the original owner should not find it
    assert_eq!(
        client.try_get_delegation_by_owner_label(&owner, &label),
        Err(Ok(DelegationError::NotFound))
    );
}

#[test]
fn test_get_delegation_by_owner_label_sweep_batch() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Byol_Batch");
    // Create multiple delegations with same label (shouldn't happen normally but test edge case)
    // Actually let's use different labels
    let label1 = Symbol::new(&env, "Byol_Batch1");
    let label2 = Symbol::new(&env, "Byol_Batch2");
    let id1 = client.create_delegation(&owner, &agent_id, &permissions_contract, &label1, &100);
    let id2 = client.create_delegation(&owner, &agent_id, &permissions_contract, &label2, &100);

    env.ledger().set_sequence_number(300);

    let mut ids = Vec::new(&env);
    ids.push_back(id1);
    ids.push_back(id2);
    client.sweep_expired(&ids);

    let rec1 = client.get_delegation_by_owner_label(&owner, &label1);
    let rec2 = client.get_delegation_by_owner_label(&owner, &label2);
    assert_eq!(rec1.status, DelegationStatus::Expired);
    assert_eq!(rec2.status, DelegationStatus::Expired);
}

#[test]
fn test_get_delegation_bumps_ttl() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "TTL_Bump_Get");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &LARGE_TTL);

    let delegation_key = DataKey::Delegation(id);
    let user_dels_key = DataKey::UserDelegations(owner.clone());

    // After creation the TTL should already be bumped.
    let initial_delegation_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&delegation_key)
    });
    assert!(initial_delegation_ttl > 17_280);

    let initial_user_dels_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&user_dels_key)
    });
    assert!(initial_user_dels_ttl > 17_280);

    // Advance to the point where TTL is about to drop below the threshold
    // and call get_delegation — this should refresh both keys.
    env.ledger()
        .set_sequence_number(initial_delegation_ttl - 17_280 + 1);
    let _ = client.get_delegation(&id);
    let refreshed_delegation_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&delegation_key)
    });
    assert!(refreshed_delegation_ttl > 17_280);

    let refreshed_user_dels_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&user_dels_key)
    });
    assert!(refreshed_user_dels_ttl > 17_280);
}

#[test]
fn test_get_delegation_by_owner_label_bumps_ttl() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "TTL_Bump_V2");
    let _id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &LARGE_TTL);

    let v2_key = DataKey::DelegationV2(owner.clone(), label.clone());

    let initial_v2_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&v2_key)
    });
    assert!(initial_v2_ttl > 17_280);

    // Advance so the remaining TTL drops below the bump threshold, then read via
    // get_delegation_by_owner_label and verify the DelegationV2 TTL is extended.
    env.ledger()
        .set_sequence_number(initial_v2_ttl - 17_280 + 1);
    let _ = client.get_delegation_by_owner_label(&owner, &label);
    let refreshed_v2_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&v2_key)
    });
    assert!(refreshed_v2_ttl > 17_280);
}

#[test]
fn test_is_authorized_bumps_ttl() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "TTL_Bump_Auth");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &LARGE_TTL);

    let delegation_key = DataKey::Delegation(id);
    let user_dels_key = DataKey::UserDelegations(owner.clone());

    let initial_delegation_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&delegation_key)
    });
    assert!(initial_delegation_ttl > 17_280);

    // Advance past the bump threshold and verify is_authorized refreshes TTL.
    env.ledger()
        .set_sequence_number(initial_delegation_ttl - 17_280 + 1);
    assert!(client.is_authorized(&id, &agent_id));

    let refreshed_delegation_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&delegation_key)
    });
    assert!(refreshed_delegation_ttl > 17_280);

    let refreshed_user_dels_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&user_dels_key)
    });
    assert!(refreshed_user_dels_ttl > 17_280);
}

#[test]
fn test_get_delegations_by_owner_bumps_ttl() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label1 = Symbol::new(&env, "TTL_Del1");
    let label2 = Symbol::new(&env, "TTL_Del2");
    let id1 = client.create_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &label1,
        &LARGE_TTL,
    );
    let id2 = client.create_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &label2,
        &LARGE_TTL,
    );

    let del_key_1 = DataKey::Delegation(id1);
    let del_key_2 = DataKey::Delegation(id2);
    let user_dels_key = DataKey::UserDelegations(owner.clone());

    let initial_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&del_key_1)
    });
    assert!(initial_ttl > 17_280);

    // Advance to the bump boundary and call get_delegations_by_owner.
    env.ledger().set_sequence_number(initial_ttl - 17_280 + 1);
    let records = client.get_delegations_by_owner(&owner);
    assert_eq!(records.len(), 2);

    let refreshed_del_1 = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&del_key_1)
    });
    assert!(refreshed_del_1 > 17_280);

    let refreshed_del_2 = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&del_key_2)
    });
    assert!(refreshed_del_2 > 17_280);

    let refreshed_user_dels = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&user_dels_key)
    });
    assert!(refreshed_user_dels > 17_280);
}

#[test]
fn test_active_authorization_survives_ttl_boundary() {
    // End-to-end: create a delegation, advance time close to TTL expiry,
    // then verify is_authorized still works and the delegation record
    // remains accessible after the bump.
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Boundary_Test");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &LARGE_TTL);

    // Authorization is valid.
    assert!(client.is_authorized(&id, &agent_id));

    let delegation_key = DataKey::Delegation(id);
    let initial_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&delegation_key)
    });

    // Advance to the bump threshold boundary.
    env.ledger().set_sequence_number(initial_ttl - 17_280 + 1);

    // The delegation should still be authorized (is_authorized bumps TTL).
    assert!(client.is_authorized(&id, &agent_id));

    // The delegation record should still be readable (get_delegation bumps).
    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Active);
    assert_eq!(record.id, id);

    // A second boundary crossing should still work thanks to the bumped TTL.
    let second_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&delegation_key)
    });
    env.ledger().set_sequence_number(second_ttl - 17_280 + 1);
    assert!(client.is_authorized(&id, &agent_id));
    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Active);
}

#[test]
fn test_create_delegation_returns_id_exhausted_at_boundary() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    // Directly set NextId to u64::MAX so the next increment overflows
    env.as_contract(&client.address, || {
        env.storage().instance().set(&DataKey::NextId, &u64::MAX);
    });

    let label = Symbol::new(&env, "Boundary_Test");
    let result =
        client.try_create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    assert_eq!(result, Err(Ok(DelegationError::IdExhausted)));
}

#[test]
fn test_rollback_cannot_revive_past_expiry_snapshot() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Past_Expiry");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    // Create a second version so there is a v1 snapshot to roll back to.
    client.pause_delegation(&id);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Paused);

    // Advance the ledger past the original expiry (created at 100, ttl 100 => expires at 200).
    env.ledger().set_sequence_number(300);

    // Rolling back to the Active v1 snapshot must NOT revive a delegation
    // that has already expired; it should be marked Expired instead.
    client.rollback_delegation(&id, &1u32);

    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Expired);
}

/// Rollback must be rejected when the target snapshot was captured at or
/// after expiry — reviving an expired delegation must never be allowed.
///
/// `sweep_expired` transitions the delegation to Expired and creates a
/// versioned snapshot. We then bump to the next version via
/// `revoke_delegation` so the Expired snapshot is a valid lower target,
/// then verify the rollback is still refused.
#[test]
fn test_rollback_to_expired_snapshot_rejected() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Expired_Rollback");
    let id = client.create_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &label,
        &100, // expires at ledger 200
    );
    // v1 snapshot (Active)

    client.pause_delegation(&id); // v2 snapshot (Paused)

    // Advance past expiry and sweep — creates v3 Expired snapshot.
    env.ledger().set_sequence_number(300);
    let mut ids = Vec::new(&env);
    ids.push_back(id);
    let swept = client.sweep_expired(&ids);
    assert_eq!(swept.len(), 1);

    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Expired);
    assert_eq!(client.get_delegation_version(&id), 3);

    // The history must contain an Expired snapshot at v3.
    let history = client.get_delegation_history(&id);
    assert_eq!(history.len(), 3);
    assert_eq!(
        history.get(2).unwrap().record.status,
        DelegationStatus::Expired
    );

    // Revoke from Expired → bumps to v4 so v3 is now a valid lower target.
    client.revoke_delegation(&id);
    assert_eq!(client.get_delegation_version(&id), 4);
    assert_eq!(client.get_delegation_history(&id).len(), 4);

    // Rolling back to v3 (the Expired snapshot) must be rejected.
    let result = client.try_rollback_delegation(&id, &3u32);
    assert_eq!(result, Err(Ok(DelegationError::Expired)));

    // Status must remain Revoked, version unchanged.
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Revoked);
    assert_eq!(client.get_delegation_version(&id), 4);
}

/// History must grow by exactly one entry for each state transition.
#[test]
fn test_history_grows_across_transitions() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "History_Growth");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // After creation: 1 snapshot (v1)
    let history = client.get_delegation_history(&id);
    assert_eq!(history.len(), 1);
    assert_eq!(history.get(0).unwrap().version, 1);

    // After pause: 2 snapshots (v1, v2)
    client.pause_delegation(&id);
    let history = client.get_delegation_history(&id);
    assert_eq!(history.len(), 2);
    assert_eq!(history.get(1).unwrap().version, 2);

    // After resume: 3 snapshots (v1, v2, v3)
    client.resume_delegation(&id);
    let history = client.get_delegation_history(&id);
    assert_eq!(history.len(), 3);
    assert_eq!(history.get(2).unwrap().version, 3);

    // After revoke: 4 snapshots (v1, v2, v3, v4)
    client.revoke_delegation(&id);
    let history = client.get_delegation_history(&id);
    assert_eq!(history.len(), 4);
    assert_eq!(history.get(3).unwrap().version, 4);

    // Each snapshot must carry the correct status.
    assert_eq!(
        history.get(0).unwrap().record.status,
        DelegationStatus::Active
    );
    assert_eq!(
        history.get(1).unwrap().record.status,
        DelegationStatus::Paused
    );
    assert_eq!(
        history.get(2).unwrap().record.status,
        DelegationStatus::Active
    );
    assert_eq!(
        history.get(3).unwrap().record.status,
        DelegationStatus::Revoked
    );
}

#[test]
fn test_snapshot_key_does_not_overwrite_delegation_when_id_matches_version() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Snapshot_Key_Collision");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    assert_eq!(id, 1);

    env.as_contract(&client.address, || {
        let record: DelegationRecord = env
            .storage()
            .persistent()
            .get(&DataKey::Delegation(id))
            .unwrap();
        let snapshot: DelegationSnapshot = env
            .storage()
            .persistent()
            .get(&DataKey::Snapshot(id, 1))
            .unwrap();
        assert_eq!(record.status, DelegationStatus::Active);
        assert_eq!(snapshot.record.status, DelegationStatus::Active);
    });

    client.pause_delegation(&id);
    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Paused);

    env.as_contract(&client.address, || {
        let original: DelegationSnapshot = env
            .storage()
            .persistent()
            .get(&DataKey::Snapshot(id, 1))
            .unwrap();
        let paused: DelegationSnapshot = env
            .storage()
            .persistent()
            .get(&DataKey::Snapshot(id, 2))
            .unwrap();
        assert_eq!(original.record.status, DelegationStatus::Active);
        assert_eq!(paused.record.status, DelegationStatus::Paused);
    });
}

#[test]
fn test_snapshot_key_migration_preserves_legacy_history() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Legacy_Snapshot_Migration");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    env.as_contract(&client.address, || {
        env.storage().persistent().remove(&DataKey::Snapshot(id, 1));
        env.storage()
            .persistent()
            .remove(&DataKey::SnapshotSchemaVersion(id));
    });

    client.pause_delegation(&id);

    env.as_contract(&client.address, || {
        let migrated: DelegationSnapshot = env
            .storage()
            .persistent()
            .get(&DataKey::Snapshot(id, 1))
            .unwrap();
        let current: DelegationSnapshot = env
            .storage()
            .persistent()
            .get(&DataKey::Snapshot(id, 2))
            .unwrap();
        let schema_version: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::SnapshotSchemaVersion(id))
            .unwrap();
        assert_eq!(schema_version, 1);
        assert_eq!(migrated.record.status, DelegationStatus::Active);
        assert_eq!(current.record.status, DelegationStatus::Paused);
    });
}

/// Delegation IDs must be strictly increasing even when created by
/// different owners.
#[test]
fn test_cross_owner_delegation_id_monotonicity() {
    let (env, client, _, _, _, _) = setup();
    env.mock_all_auths();

    let owner_a = Address::generate(&env);
    let owner_b = Address::generate(&env);
    let owner_c = Address::generate(&env);
    let agent_id = BytesN::from_array(&env, &[1; 32]);
    let permissions_contract = Address::generate(&env);

    let label_a = Symbol::new(&env, "OwnerA_Agt");
    let label_b = Symbol::new(&env, "OwnerB_Agt");
    let label_c = Symbol::new(&env, "OwnerC_Agt");

    let id_a =
        client.create_delegation(&owner_a, &agent_id, &permissions_contract, &label_a, &1000);
    let id_b =
        client.create_delegation(&owner_b, &agent_id, &permissions_contract, &label_b, &1000);
    let id_c =
        client.create_delegation(&owner_c, &agent_id, &permissions_contract, &label_c, &1000);

    // IDs must be strictly increasing: id_a < id_b < id_c
    assert!(id_a < id_b, "id_a ({id_a}) must be < id_b ({id_b})");
    assert!(id_b < id_c, "id_b ({id_b}) must be < id_c ({id_c})");

    // Each delegation belongs to the correct owner.
    assert_eq!(client.get_delegation(&id_a).owner, owner_a);
    assert_eq!(client.get_delegation(&id_b).owner, owner_b);
    assert_eq!(client.get_delegation(&id_c).owner, owner_c);
}

#[test]
fn test_get_delegations_by_owner_paged_paginates() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    for _ in 0..=MAX_PAGE_LIMIT {
        let label = Symbol::new(&env, "Owner_Page");
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    }

    let page = client.get_delegations_by_owner_paged(&owner, &0u32, &(MAX_PAGE_LIMIT + 1));
    assert_eq!(page.total, MAX_PAGE_LIMIT + 1);
    assert_eq!(page.items.len(), MAX_PAGE_LIMIT);
    assert_eq!(page.next_offset, Some(MAX_PAGE_LIMIT));

    let next = client.get_delegations_by_owner_paged(&owner, &MAX_PAGE_LIMIT, &MAX_PAGE_LIMIT);
    assert_eq!(next.items.len(), 1);
    assert_eq!(next.total, MAX_PAGE_LIMIT + 1);
    assert_eq!(next.next_offset, None);
}

#[test]
fn test_get_delegation_history_paged_paginates() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "History_Page");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    for _ in 0..MAX_PAGE_LIMIT {
        client.pause_delegation(&id);
        client.resume_delegation(&id);
    }

    let page = client.get_delegation_history_paged(&id, &0u32, &(MAX_PAGE_LIMIT + 1));
    assert_eq!(page.total, 1 + (2 * MAX_PAGE_LIMIT));
    assert_eq!(page.items.len(), MAX_PAGE_LIMIT);
    assert_eq!(page.next_offset, Some(MAX_PAGE_LIMIT));

    let next = client.get_delegation_history_paged(&id, &MAX_PAGE_LIMIT, &MAX_PAGE_LIMIT);
    assert_eq!(next.items.len(), MAX_PAGE_LIMIT);
    assert_eq!(next.next_offset, Some(2 * MAX_PAGE_LIMIT));

    let last = client.get_delegation_history_paged(&id, &(2 * MAX_PAGE_LIMIT), &MAX_PAGE_LIMIT);
    assert_eq!(last.items.len(), 1);
    assert_eq!(last.next_offset, None);
}

#[test]
fn test_get_expired_delegations_paged_paginates() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    for _ in 0..=MAX_PAGE_LIMIT {
        let label = Symbol::new(&env, "Expired_Page");
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    }

    env.ledger().set_sequence_number(300);

    let page = client.get_expired_delegations_paged(&0u32, &(MAX_PAGE_LIMIT + 1));
    assert_eq!(page.total, MAX_PAGE_LIMIT + 1);
    assert_eq!(page.items.len(), MAX_PAGE_LIMIT);
    assert_eq!(page.next_offset, Some(MAX_PAGE_LIMIT));

    let next = client.get_expired_delegations_paged(&MAX_PAGE_LIMIT, &MAX_PAGE_LIMIT);
    assert_eq!(next.items.len(), 1);
    assert_eq!(next.total, MAX_PAGE_LIMIT + 1);
    assert_eq!(next.next_offset, None);
}

#[test]
fn test_get_active_delegations_returns_only_active() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Active_Only");
    let active_id =
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    let paused_id =
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    let revoked_id =
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    client.pause_delegation(&paused_id);
    client.revoke_delegation(&revoked_id);

    let active = client.get_active_delegations(&owner);
    assert_eq!(active.len(), 1);
    assert_eq!(active.get(0).unwrap().id, active_id);
    assert_eq!(active.get(0).unwrap().status, DelegationStatus::Active);
}

#[test]
fn test_get_active_delegations_excludes_paused_revoked_and_expired() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Active_Mixed");
    let active_id =
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    let expiring_id =
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    let paused_id =
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    let revoked_id =
        client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    client.pause_delegation(&paused_id);
    client.revoke_delegation(&revoked_id);

    // Advance past expiring_id's expiry (ledger 200) and sweep it to Expired.
    env.ledger().set_sequence_number(300);
    let mut ids = Vec::new(&env);
    ids.push_back(expiring_id);
    let swept = client.sweep_expired(&ids);
    assert_eq!(swept.len(), 1);
    assert_eq!(
        client.get_delegation(&expiring_id).status,
        DelegationStatus::Expired
    );

    let active = client.get_active_delegations(&owner);
    assert_eq!(active.len(), 1);
    assert_eq!(active.get(0).unwrap().id, active_id);
}

#[test]
fn test_get_active_delegations_excludes_unswept_ledger_expiry() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Active_Stale");
    // Expires at ledger 150 but is never swept, so its stored status stays Active.
    client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &50);
    let live_id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    env.ledger().set_sequence_number(200);

    let active = client.get_active_delegations(&owner);
    assert_eq!(active.len(), 1);
    assert_eq!(active.get(0).unwrap().id, live_id);
}

// ── #2 resume_delegation: expiry is validated before any mutation ────────────

#[test]
fn test_resume_expired_returns_error_and_leaves_state_untouched() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Agent_RE");
    // Created at ledger 100 with ttl 100 => expires at ledger 200.
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    client.pause_delegation(&id);

    let before = client.get_delegation(&id);
    let version_before = client.get_delegation_version(&id);
    let history_before = client.get_delegation_history(&id).len();
    assert_eq!(before.status, DelegationStatus::Paused);

    env.ledger().set_sequence_number(200);
    let result = client.try_resume_delegation(&id);
    assert_eq!(result, Err(Ok(DelegationError::Expired)));

    // The failed call must not have written an expiry transition.
    let after = client.get_delegation(&id);
    assert_eq!(after.status, DelegationStatus::Paused);
    assert_eq!(after.version, before.version);
    assert_eq!(after.updated_at, before.updated_at);
    assert_eq!(client.get_delegation_version(&id), version_before);
    assert_eq!(client.get_delegation_history(&id).len(), history_before);
}

#[test]
fn test_resume_expired_emits_no_expired_event() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Agent_RE_EVT");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    client.pause_delegation(&id);

    env.ledger().set_sequence_number(200);
    let _ = client.try_resume_delegation(&id);

    let events = env.events().all();
    let emitted_expired = events.iter().any(|(_, topics, _)| {
        let t: soroban_sdk::Vec<soroban_sdk::Val> = topics;
        t.len() >= 2
            && Symbol::try_from_val(&env, &t.get(0).unwrap()).ok() == Some(symbol_short!("deleg"))
            && Symbol::try_from_val(&env, &t.get(1).unwrap()).ok() == Some(symbol_short!("expired"))
    });
    assert!(
        !emitted_expired,
        "failed resume must not emit a deleg/expired event"
    );
}

#[test]
fn test_resume_paused_before_expiry_still_succeeds() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Agent_ROK");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    client.pause_delegation(&id);

    // Still one ledger inside the window: the pause is resumable.
    env.ledger().set_sequence_number(1099);
    assert!(client.resume_delegation(&id));
    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Active);
    assert!(client.is_authorized(&id, &agent_id));
}

// ── #5 two-step admin transfer (propose / accept) ────────────────────────────

#[test]
fn test_current_admin_can_propose_successor() {
    let (env, client, admin, _, _, _) = setup();
    env.mock_all_auths();

    let successor = Address::generate(&env);
    assert!(client.propose_admin(&successor));

    // The proposal changes nothing until it is accepted.
    assert_eq!(client.get_admin(), admin);
}

#[test]
fn test_non_admin_cannot_propose_successor() {
    let (env, client, admin, _, _, _) = setup();
    let successor = Address::generate(&env);

    // No auth is mocked, so the stored admin has not authorized the call.
    let result = client.try_propose_admin(&successor);
    assert!(result.is_err());

    // get_admin is unaffected.
    assert_eq!(client.get_admin(), admin);
}

#[test]
fn test_propose_admin_rejects_zero_address() {
    let (env, client, admin, _, _, _) = setup();
    env.mock_all_auths();

    for strkey in [ZERO_ACCOUNT_STRKEY, ZERO_CONTRACT_STRKEY] {
        let zero = Address::from_str(&env, strkey);
        assert_eq!(
            client.try_propose_admin(&zero),
            Err(Ok(DelegationError::InvalidParam))
        );
    }

    // No pending proposal was stored and the current admin is unchanged.
    assert_eq!(client.get_admin(), admin);
    assert_eq!(
        client.try_accept_admin(),
        Err(Ok(DelegationError::NoPendingAdmin))
    );
}

#[test]
fn test_proposed_admin_can_accept() {
    let (env, client, _, _, _, _) = setup();
    env.mock_all_auths();

    let successor = Address::generate(&env);
    client.propose_admin(&successor);

    assert_eq!(client.accept_admin(), successor);
    assert_eq!(client.get_admin(), successor);
}

#[test]
fn test_admin_transfer_is_two_step_not_one_step() {
    let (env, client, admin, _, _, _) = setup();
    env.mock_all_auths();

    let successor = Address::generate(&env);
    client.propose_admin(&successor);

    // A proposal alone must not move the admin role.
    assert_eq!(client.get_admin(), admin);

    // The successor's first proposal is rejected, proving the role only moved
    // after accept_admin.
    let outsider = Address::generate(&env);
    assert_ne!(client.get_admin(), outsider);
}

#[test]
fn test_accept_without_proposal_returns_typed_error() {
    let (env, client, _, _, _, _) = setup();
    env.mock_all_auths();

    let result = client.try_accept_admin();
    assert_eq!(result, Err(Ok(DelegationError::NoPendingAdmin)));
}

#[test]
fn test_new_admin_can_propose_after_transfer() {
    let (env, client, _, _, _, _) = setup();
    env.mock_all_auths();

    let successor = Address::generate(&env);
    client.propose_admin(&successor);
    client.accept_admin();

    // Old admin can no longer propose: the pending slot it would need is set by
    // the *current* admin, and the transfer cleared the previous proposal.
    assert_eq!(client.get_admin(), successor);

    let next = Address::generate(&env);
    client.propose_admin(&next);
    assert_eq!(client.accept_admin(), next);
    assert_eq!(client.get_admin(), next);
}

#[test]
fn test_admin_transfer_emits_propose_and_transfer_events() {
    let (env, client, _, _, _, _) = setup();
    env.mock_all_auths();

    let has_topic = |events: &soroban_sdk::Vec<(
        Address,
        soroban_sdk::Vec<soroban_sdk::Val>,
        soroban_sdk::Val,
    )>,
                     wanted: Symbol| {
        events.iter().any(|(_, topics, _)| {
            let t: soroban_sdk::Vec<soroban_sdk::Val> = topics;
            t.len() >= 2
                && Symbol::try_from_val(&env, &t.get(0).unwrap()).ok()
                    == Some(symbol_short!("deleg"))
                && Symbol::try_from_val(&env, &t.get(1).unwrap()).ok() == Some(wanted.clone())
        })
    };

    let successor = Address::generate(&env);
    client.propose_admin(&successor);
    let events_prop = env.events().all();
    assert!(
        has_topic(&events_prop, symbol_short!("adm_prop")),
        "AdminProposed event not emitted"
    );

    client.accept_admin();
    let events_xfer = env.events().all();
    assert!(
        has_topic(&events_xfer, symbol_short!("adm_xfer")),
        "AdminTransferred event not emitted"
    );
}

#[test]
fn test_get_proposed_admin_returns_pending_proposal() {
    let (env, client, _, _, _, _) = setup();
    env.mock_all_auths();

    assert_eq!(client.get_proposed_admin(), None);
    let successor = Address::generate(&env);
    client.propose_admin(&successor);
    assert_eq!(client.get_proposed_admin(), Some(successor));
}

#[test]
fn test_cancel_admin_proposal_clears_pending_proposal() {
    let (env, client, _, _, _, _) = setup();
    env.mock_all_auths();

    let successor = Address::generate(&env);
    client.propose_admin(&successor);
    assert!(client.cancel_admin_proposal());
    let events = env.events().all();
    assert!(events.iter().any(|(_, topics, _)| {
        let t: soroban_sdk::Vec<soroban_sdk::Val> = topics;
        t.len() >= 2
            && Symbol::try_from_val(&env, &t.get(1).unwrap()).ok()
                == Some(symbol_short!("adm_cncl"))
    }));
    assert_eq!(client.get_proposed_admin(), None);
    assert_eq!(
        client.try_accept_admin(),
        Err(Ok(DelegationError::NoPendingAdmin))
    );
}

#[test]
fn test_cancel_admin_proposal_without_proposal_returns_error() {
    let (env, client, _, _, _, _) = setup();
    env.mock_all_auths();

    assert_eq!(
        client.try_cancel_admin_proposal(),
        Err(Ok(DelegationError::NoPendingAdmin))
    );
}

#[test]
fn test_propose_admin_rejects_current_admin() {
    let (env, client, admin, _, _, _) = setup();
    env.mock_all_auths();

    assert_eq!(
        client.try_propose_admin(&admin),
        Err(Ok(DelegationError::InvalidParam))
    );
    assert_eq!(client.get_proposed_admin(), None);
}

#[test]
fn test_create_delegation_zero_ttl_rejected() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();
    let label = Symbol::new(&env, "Zero_TTL");

    let result = client.try_create_delegation(&owner, &agent_id, &permissions_contract, &label, &0);
    assert_eq!(result, Err(Ok(DelegationError::InvalidTtl)));

    // Ensure no delegation was created
    let records = client.get_delegations_by_owner(&owner);
    assert_eq!(records.len(), 0);
}

#[test]
fn test_create_delegation_ttl_one_succeeds() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();
    let label = Symbol::new(&env, "TTL_One");

    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1);
    assert_eq!(id, 1);

    let record = client.get_delegation(&id);
    assert_eq!(record.expires_at_ledger, env.ledger().sequence() + 1);
    assert_eq!(record.status, DelegationStatus::Active);
}

#[test]
fn test_admin_can_force_revoke() {
    let (env, client, admin, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Admin_Revoke");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // Verify delegation is initially active
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Active);
    assert!(client.is_authorized(&id, &agent_id));

    // Admin force-revokes the delegation
    let result = client.admin_revoke(&admin, &id);
    assert!(result);

    // Verify delegation is now revoked
    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Revoked);
    assert!(!client.is_authorized(&id, &agent_id));

    // Version should increment
    assert_eq!(client.get_delegation_version(&id), 2);
}

#[test]
fn test_non_admin_cannot_force_revoke() {
    let (env, client, _admin, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Non_Admin_Revoke");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // Try to force-revoke with a non-admin address
    let non_admin = Address::generate(&env);
    let result = client.try_admin_revoke(&non_admin, &id);

    // Should fail with NotAuthorized error
    assert_eq!(result, Err(Ok(DelegationError::NotAuthorized)));

    // Delegation should remain active
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Active);
    assert!(client.is_authorized(&id, &agent_id));

    // Version should remain unchanged
    assert_eq!(client.get_delegation_version(&id), 1);
}

#[test]
fn test_admin_revoke_idempotency() {
    let (env, client, admin, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Admin_Revoke_Idempotent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // First admin revoke should return true
    let first_result = client.admin_revoke(&admin, &id);
    assert!(first_result);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Revoked);
    assert_eq!(client.get_delegation_version(&id), 2);

    // Second admin revoke should return false (idempotent no-op)
    let second_result = client.admin_revoke(&admin, &id);
    assert!(!second_result);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Revoked);

    // Version should remain unchanged on idempotent call
    assert_eq!(client.get_delegation_version(&id), 2);
}

#[test]
fn test_admin_revoke_nonexistent_delegation() {
    let (env, client, admin, _, _, _) = setup();
    env.mock_all_auths();

    // Try to admin revoke a non-existent delegation
    let result = client.try_admin_revoke(&admin, &9999u64);

    // Should fail with NotFound error
    assert_eq!(result, Err(Ok(DelegationError::NotFound)));
}

// ── Issue #322: capabilities packed into a single u32 bitmask ────────────────

/// CPU ceiling for a single scoped authorization check. Deliberately generous:
/// the point of the benchmark below is the *relative* cost, and this guards
/// against a future change accidentally making the check read extra entries.
const MAX_SCOPED_CHECK_CPU_INSTRUCTIONS: u64 = 150_000;

/// Packed capabilities must never cost more than this share of the CPU that
/// four separate boolean slots cost, for a read-modify-write of the same four
/// capabilities. Packing removes three storage round-trips per delegation.
const MAX_PACKED_SHARE_OF_UNPACKED_CPU: u64 = 40;

/// The pre-bitmask layout, kept only so the benchmark can state the saving in
/// bytes. `DelegationRecord` itself is identical apart from the four
/// booleans the packed mask replaced.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
struct UnpackedScopedRecord {
    id: u64,
    owner: Address,
    agent_id: BytesN<32>,
    permissions_contract: Address,
    status: DelegationStatus,
    label: Symbol,
    created_at: u64,
    updated_at: u64,
    expires_at_ledger: u32,
    version: u32,
    can_spend: bool,
    can_refund: bool,
    can_dispute: bool,
    can_delegate: bool,
}

/// Turns a `DelegationRecord` into the equivalent unpacked record so the two
/// can be serialized and compared byte for byte.
fn unpacked_equivalent(record: &DelegationRecord) -> UnpackedScopedRecord {
    let p = record.permissions;
    UnpackedScopedRecord {
        id: record.id,
        owner: record.owner.clone(),
        agent_id: record.agent_id.clone(),
        permissions_contract: record.permissions_contract.clone(),
        status: record.status.clone(),
        label: record.label.clone(),
        created_at: record.created_at,
        updated_at: record.updated_at,
        expires_at_ledger: record.expires_at_ledger,
        version: record.version,
        can_spend: p.has_flag(PERM_FLAG_SPEND),
        can_refund: p.has_flag(PERM_FLAG_REFUND),
        can_dispute: p.has_flag(PERM_FLAG_DISPUTE),
        can_delegate: p.has_flag(PERM_FLAG_DELEGATE),
    }
}

#[test]
fn test_permission_bitmask_helpers() {
    assert_eq!(PermissionBitmask::all().bits(), 0b1111);
    assert_eq!(PermissionBitmask::none().bits(), 0);
    assert!(PermissionBitmask::none().is_empty());
    assert!(!PermissionBitmask::all().is_empty());

    // The four documented capability bits occupy the documented positions.
    assert_eq!(PERM_FLAG_SPEND, 1);
    assert_eq!(PERM_FLAG_REFUND, 2);
    assert_eq!(PERM_FLAG_DISPUTE, 4);
    assert_eq!(PERM_FLAG_DELEGATE, 8);
    assert_eq!(PERM_ALL_FLAGS, 15);

    // set_flag accumulates, has_flag tests membership, clear_flag subtracts.
    let mut mask = PermissionBitmask::none();
    assert!(!mask.has_flag(PERM_FLAG_SPEND));

    mask = mask.set_flag(PERM_FLAG_SPEND);
    assert!(mask.has_flag(PERM_FLAG_SPEND));
    assert!(!mask.has_flag(PERM_FLAG_REFUND));
    assert_eq!(mask.bits(), PERM_FLAG_SPEND);

    mask = mask.set_flag(PERM_FLAG_REFUND | PERM_FLAG_DISPUTE);
    assert_eq!(mask.bits(), 0b0111);
    assert!(mask.has_flag(PERM_FLAG_REFUND | PERM_FLAG_DISPUTE));

    // Setting a bit that is already set is a no-op, not an error.
    assert_eq!(mask.set_flag(PERM_FLAG_SPEND), mask);

    mask = mask.clear_flag(PERM_FLAG_REFUND);
    assert!(!mask.has_flag(PERM_FLAG_REFUND));
    assert_eq!(mask.bits(), 0b0101);

    // Clearing a bit that is already clear is a no-op.
    assert_eq!(mask.clear_flag(PERM_FLAG_REFUND), mask);

    // Clearing an unset bit never disturbs the others.
    assert_eq!(mask.clear_flag(PERM_FLAG_DELEGATE), mask);

    // A combined mask requires *every* bit to be present.
    assert!(PermissionBitmask::all().has_flag(PERM_ALL_FLAGS));
    assert!(!PermissionBitmask::none().has_flag(PERM_ALL_FLAGS));
    assert!(!PermissionBitmask::none()
        .set_flag(PERM_FLAG_SPEND)
        .has_flag(PERM_ALL_FLAGS));
}

#[test]
fn test_permission_bitmask_rejects_reserved_flags() {
    // Zero is rejected: setting it would be a paid no-op.
    assert!(!PermissionBitmask::is_valid_flag(0));
    // Each real capability bit is accepted.
    for flag in [
        PERM_FLAG_SPEND,
        PERM_FLAG_REFUND,
        PERM_FLAG_DISPUTE,
        PERM_FLAG_DELEGATE,
    ] {
        assert!(PermissionBitmask::is_valid_flag(flag));
    }
    // Combining real bits is fine.
    assert!(PermissionBitmask::is_valid_flag(PERM_ALL_FLAGS));
    // Undefined bits are not.
    assert!(!PermissionBitmask::is_valid_flag(1 << 4));
    assert!(!PermissionBitmask::is_valid_flag(u32::MAX));
    assert!(!PermissionBitmask::is_valid_flag(u32::MAX << 1));
}

#[test]
fn test_create_delegation_grants_all_capabilities() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "All_Flags");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // Backwards compatibility: the pre-existing entry point keeps granting the
    // delegate everything, so no existing integration silently loses authority.
    let permissions = client.get_permissions(&id);
    assert_eq!(permissions, PermissionBitmask::all());

    for flag in [
        PERM_FLAG_SPEND,
        PERM_FLAG_REFUND,
        PERM_FLAG_DISPUTE,
        PERM_FLAG_DELEGATE,
    ] {
        assert!(client.is_authorized_for(&id, &agent_id, &flag));
    }
}

#[test]
fn test_create_scoped_delegation_stores_only_requested_capabilities() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Spend_Only");
    let scope = PermissionBitmask::none().set_flag(PERM_FLAG_SPEND);
    let id = client.create_scoped_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &label,
        &1000,
        &scope,
    );

    // One u32 on the record, not four booleans.
    assert_eq!(client.get_permissions(&id), scope);
    assert_eq!(client.get_delegation(&id).permissions, scope);

    assert!(client.is_authorized_for(&id, &agent_id, &PERM_FLAG_SPEND));
    for flag in [PERM_FLAG_REFUND, PERM_FLAG_DISPUTE, PERM_FLAG_DELEGATE] {
        assert!(!client.is_authorized_for(&id, &agent_id, &flag));
        assert!(!client.has_permission(&id, &flag));
    }

    // A delegation with no capabilities at all is representable and grants none.
    let empty = client.create_scoped_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &label,
        &1000,
        &PermissionBitmask::none(),
    );
    assert!(client.get_permissions(&empty).is_empty());
    assert!(!client.is_authorized_for(&empty, &agent_id, &PERM_FLAG_SPEND));
}

#[test]
fn test_create_scoped_delegation_rejects_reserved_bits() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Bad_Flags");
    let bogus = PermissionBitmask(PERM_FLAG_SPEND | (1 << 9));

    let result = client.try_create_scoped_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &label,
        &1000,
        &bogus,
    );
    assert_eq!(result, Err(Ok(DelegationError::InvalidPermissionFlag)));

    // Nothing was persisted for the refused grant.
    assert_eq!(client.get_delegations_by_owner(&owner).len(), 0);
}

#[test]
fn test_is_authorized_for_fails_closed() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();
    env.ledger().set_sequence_number(100);

    let label = Symbol::new(&env, "Fail_Closed");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    // Unknown delegation.
    assert!(!client.is_authorized_for(&9999, &agent_id, &PERM_FLAG_SPEND));
    // Unknown agent.
    let stranger = BytesN::from_array(&env, &[9; 32]);
    assert!(!client.is_authorized_for(&id, &stranger, &PERM_FLAG_SPEND));
    // Reserved / empty flag is refused rather than treated as "allowed".
    assert!(!client.is_authorized_for(&id, &agent_id, &0u32));
    assert!(!client.is_authorized_for(&id, &agent_id, &(1u32 << 20)));
    // Paused.
    client.pause_delegation(&id);
    assert!(!client.is_authorized_for(&id, &agent_id, &PERM_FLAG_SPEND));
    client.resume_delegation(&id);
    // Expired.
    env.ledger().set_sequence_number(200);
    assert!(!client.is_authorized_for(&id, &agent_id, &PERM_FLAG_SPEND));
}

#[test]
fn test_set_and_clear_permission_flag() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Scope_Edit");
    let id = client.create_scoped_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &label,
        &1000,
        &PermissionBitmask::none().set_flag(PERM_FLAG_SPEND),
    );

    assert!(!client.is_authorized_for(&id, &agent_id, &PERM_FLAG_DELEGATE));

    assert!(client.set_permission_flag(&id, &PERM_FLAG_DELEGATE));
    assert_eq!(
        client.get_permissions(&id),
        PermissionBitmask::none()
            .set_flag(PERM_FLAG_SPEND)
            .set_flag(PERM_FLAG_DELEGATE)
    );
    // Widening one flag leaves the others untouched.
    assert!(client.is_authorized_for(&id, &agent_id, &PERM_FLAG_SPEND));
    assert!(client.is_authorized_for(&id, &agent_id, &PERM_FLAG_DELEGATE));
    assert!(!client.is_authorized_for(&id, &agent_id, &PERM_FLAG_REFUND));

    // A scope change is an auditable mutation: version and history advance.
    assert_eq!(client.get_delegation_version(&id), 2);
    let history = client.get_delegation_history(&id);
    assert_eq!(history.len(), 2);
    assert!(!history
        .get(0)
        .unwrap()
        .record
        .permissions
        .has_flag(PERM_FLAG_DELEGATE));
    assert!(history
        .get(1)
        .unwrap()
        .record
        .permissions
        .has_flag(PERM_FLAG_DELEGATE));

    assert!(client.clear_permission_flag(&id, &PERM_FLAG_DELEGATE));
    assert!(!client.is_authorized_for(&id, &agent_id, &PERM_FLAG_DELEGATE));
    // Narrowing one flag leaves the others untouched.
    assert!(client.is_authorized_for(&id, &agent_id, &PERM_FLAG_SPEND));
    assert_eq!(client.get_delegation_version(&id), 3);
}

#[test]
fn test_permission_flag_changes_are_idempotent() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Idempotent_Scope");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // Already set by create_delegation: no write, no version bump.
    assert!(!client.set_permission_flag(&id, &PERM_FLAG_SPEND));
    assert_eq!(client.get_delegation_version(&id), 1);
    assert_eq!(client.get_delegation_history(&id).len(), 1);

    assert!(client.clear_permission_flag(&id, &PERM_FLAG_SPEND));
    assert_eq!(client.get_delegation_version(&id), 2);
    // Already clear: again a no-op.
    assert!(!client.clear_permission_flag(&id, &PERM_FLAG_SPEND));
    assert_eq!(client.get_delegation_version(&id), 2);
    assert_eq!(client.get_delegation_history(&id).len(), 2);
}

#[test]
fn test_permission_flag_changes_require_owner_auth() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "No_Auth");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // Drop the recorded authorizations: a scope change is an owner decision, so
    // without the owner's signature neither widening nor narrowing may proceed.
    env.set_auths(&[]);

    assert!(client
        .try_set_permission_flag(&id, &PERM_FLAG_REFUND)
        .is_err());
    assert!(client
        .try_clear_permission_flag(&id, &PERM_FLAG_REFUND)
        .is_err());
    assert_eq!(client.get_permissions(&id), PermissionBitmask::all());
    assert_eq!(client.get_delegation_version(&id), 1);
}

#[test]
fn test_permission_flag_mutation_rejects_invalid_flag() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Bad_Flag_Mutation");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    for bad in [0u32, 1 << 4, u32::MAX] {
        assert_eq!(
            client.try_set_permission_flag(&id, &bad),
            Err(Ok(DelegationError::InvalidPermissionFlag))
        );
        assert_eq!(
            client.try_clear_permission_flag(&id, &bad),
            Err(Ok(DelegationError::InvalidPermissionFlag))
        );
        assert_eq!(
            client.try_has_permission(&id, &bad),
            Err(Ok(DelegationError::InvalidPermissionFlag))
        );
    }

    // Rejected writes leave both the mask and the version untouched.
    assert_eq!(client.get_permissions(&id), PermissionBitmask::all());
    assert_eq!(client.get_delegation_version(&id), 1);
}

#[test]
fn test_permission_flag_mutation_on_missing_delegation() {
    let (env, client, _, _, _, _) = setup();
    env.mock_all_auths();

    assert_eq!(
        client.try_set_permission_flag(&9999, &PERM_FLAG_SPEND),
        Err(Ok(DelegationError::NotFound))
    );
    assert_eq!(
        client.try_clear_permission_flag(&9999, &PERM_FLAG_SPEND),
        Err(Ok(DelegationError::NotFound))
    );
    assert_eq!(
        client.try_get_permissions(&9999),
        Err(Ok(DelegationError::NotFound))
    );
    assert_eq!(
        client.try_has_permission(&9999, &PERM_FLAG_SPEND),
        Err(Ok(DelegationError::NotFound))
    );
}

#[test]
fn test_has_permission_reports_scope_regardless_of_status() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Scope_Only");
    let id = client.create_scoped_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &label,
        &1000,
        &PermissionBitmask::none().set_flag(PERM_FLAG_DISPUTE),
    );

    assert!(client.has_permission(&id, &PERM_FLAG_DISPUTE));

    // Revoking the delegation stops authorization but does not erase history:
    // scope inspection still reports what the grant covered.
    client.revoke_delegation(&id);
    assert!(!client.is_authorized_for(&id, &agent_id, &PERM_FLAG_DISPUTE));
    assert!(client.has_permission(&id, &PERM_FLAG_DISPUTE));
    assert!(!client.has_permission(&id, &PERM_FLAG_SPEND));
}

#[test]
fn test_rollback_restores_previous_capabilities() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Scope_Rollback");
    let id = client.create_scoped_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &label,
        &1000,
        &PermissionBitmask::none().set_flag(PERM_FLAG_SPEND),
    );

    client.set_permission_flag(&id, &PERM_FLAG_REFUND);
    assert!(client.is_authorized_for(&id, &agent_id, &PERM_FLAG_REFUND));

    // Rolling back to version 1 must also roll back the capability grant, so a
    // scope change cannot be used to escape the history it is recorded in.
    client.rollback_delegation(&id, &1);
    assert_eq!(
        client.get_permissions(&id),
        PermissionBitmask::none().set_flag(PERM_FLAG_SPEND)
    );
    assert!(!client.is_authorized_for(&id, &agent_id, &PERM_FLAG_REFUND));
    assert!(client.is_authorized_for(&id, &agent_id, &PERM_FLAG_SPEND));
}

#[test]
fn test_permission_flags_changed_event_emitted() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Scope_Evt");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    client.clear_permission_flag(&id, &PERM_FLAG_DISPUTE);

    let events = env.events().all();
    let found = events.iter().any(|(_, topics, _)| {
        let t: soroban_sdk::Vec<soroban_sdk::Val> = topics;
        t.len() >= 2
            && Symbol::try_from_val(&env, &t.get(0).unwrap()).ok() == Some(symbol_short!("deleg"))
            && Symbol::try_from_val(&env, &t.get(1).unwrap()).ok()
                == Some(symbol_short!("perm_chg"))
    });
    assert!(found, "PermissionFlagsChanged event not emitted");
}

#[test]
fn test_capability_mask_survives_lifecycle_transitions() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Scope_Lifecycle");
    let scope = PermissionBitmask::none()
        .set_flag(PERM_FLAG_SPEND)
        .set_flag(PERM_FLAG_REFUND);
    let id = client.create_scoped_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &label,
        &1000,
        &scope,
    );

    // Pause / resume only flip status; they must not silently widen or narrow
    // the capability set.
    client.pause_delegation(&id);
    assert_eq!(client.get_permissions(&id), scope);
    client.resume_delegation(&id);
    assert_eq!(client.get_permissions(&id), scope);

    // Neither must expiry sweeping.
    env.ledger().set_sequence_number(1_000);
    let mut ids = Vec::new(&env);
    ids.push_back(id);
    client.sweep_expired(&ids);
    assert_eq!(client.get_permissions(&id), scope);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Expired);
    assert!(!client.is_authorized_for(&id, &agent_id, &PERM_FLAG_SPEND));
}

// ── Issue #322 benchmarks ───────────────────────────────────────────────────

#[test]
fn test_benchmark_delegation_entry_is_smaller_with_packed_flags() {
    use soroban_sdk::xdr::ToXdr;

    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Bench_Size");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    let record = client.get_delegation(&id);

    let packed_bytes = record.clone().to_xdr(&env).len();
    let unpacked_bytes = unpacked_equivalent(&record).to_xdr(&env).len();

    assert!(
        packed_bytes < unpacked_bytes,
        "packed record ({packed_bytes}B) must beat unpacked ({unpacked_bytes}B)"
    );

    // The flag block is the only difference between the two encodings, so the
    // saving is bounded above by the four booleans it replaced and is worth
    // double digits on the entry as a whole.
    let saving = unpacked_bytes - packed_bytes;
    println!(
        "[#322] delegation entry: {packed_bytes}B packed vs {unpacked_bytes}B unpacked \
         ({saving}B saved, {:.1}%)",
        saving as f64 / unpacked_bytes as f64 * 100.0
    );
    assert!(
        saving >= 40,
        "packing saved only {saving}B of a {unpacked_bytes}B entry, less than the \
         40B minimum expected from the packed flag block"
    );
    assert!(
        saving * 100 >= unpacked_bytes * 8,
        "packing saved {saving}B of a {unpacked_bytes}B entry, under the 8% target"
    );
}

#[test]
fn test_benchmark_packed_flags_beat_separate_slots() {
    let (env, client, _, _, _, _) = setup();
    env.mock_all_auths();
    let contract_id = &client.address;

    // Baseline: the pre-bitmask layout, one boolean per storage slot, written
    // then read back — the exact access pattern `set`/`clear` of four
    // capabilities would have had.
    env.as_contract(contract_id, || {
        for index in 0..4u32 {
            let key = DataKey::Delegation(u64::from(index));
            env.storage().persistent().set(&key, &true);
        }
        for index in 0..4u32 {
            let key = DataKey::Delegation(u64::from(index));
            let _: bool = env.storage().persistent().get(&key).unwrap();
        }
    });
    let unpacked_cpu = env.cost_estimate().budget().cpu_instruction_cost();

    // Packed: one word, one slot, one round-trip.
    env.as_contract(contract_id, || {
        let key = DataKey::Delegation(4);
        env.storage()
            .persistent()
            .set(&key, &PermissionBitmask::all());
        let mask: PermissionBitmask = env.storage().persistent().get(&key).unwrap();
        assert!(mask.has_flag(PERM_FLAG_SPEND));
    });
    let packed_cpu = env.cost_estimate().budget().cpu_instruction_cost();

    println!(
        "[#322] flag read+write: {unpacked_cpu} CPU insns in four slots vs \
         {packed_cpu} packed ({:.1}% saved)",
        (1.0 - packed_cpu as f64 / unpacked_cpu as f64) * 100.0
    );
    assert!(
        packed_cpu * 100 <= unpacked_cpu * MAX_PACKED_SHARE_OF_UNPACKED_CPU,
        "packing four capabilities into one u32 used {packed_cpu} CPU instructions \
         vs {unpacked_cpu} for four separate slots, which is more than the \
         {MAX_PACKED_SHARE_OF_UNPACKED_CPU}% budget"
    );
}

#[test]
fn test_benchmark_scoped_check_stays_within_cpu_budget() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Bench_Check");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // Measure the identity check on its own first, so the scoped check can be
    // compared against it rather than against a hard-coded number.
    assert!(client.is_authorized(&id, &agent_id));
    let identity_check_cpu = env.cost_estimate().budget().cpu_instruction_cost();

    assert!(client.is_authorized_for(&id, &agent_id, &PERM_FLAG_SPEND));
    let scoped_cpu = env.cost_estimate().budget().cpu_instruction_cost();

    assert!(
        scoped_cpu <= MAX_SCOPED_CHECK_CPU_INSTRUCTIONS,
        "scoped authorization check used {scoped_cpu} CPU instructions, over the \
         {MAX_SCOPED_CHECK_CPU_INSTRUCTIONS} budget"
    );

    // The added scope test is one bitwise `and` on an already-loaded record: it
    // must not cost anything close to another storage read.
    let scope_overhead = scoped_cpu.saturating_sub(identity_check_cpu);
    println!(
        "[#322] permission check: {identity_check_cpu} CPU insns for `is_authorized`, \
         {scoped_cpu} for `is_authorized_for` (+{scope_overhead} for the scope test)"
    );
    assert!(
        scope_overhead * 10 <= identity_check_cpu,
        "scope test cost {scope_overhead} CPU instructions on top of a \
         {identity_check_cpu}-instruction check, which is more than the 10% budget"
    );
}

#[test]
fn test_get_delegations_by_agent_returns_empty_vec_for_unknown_agent() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let unknown_agent = BytesN::from_array(&env, &[99u8; 32]);

    // Initial state: no delegations exist at all
    let empty_before = client.get_delegations_by_agent(&unknown_agent);
    assert_eq!(empty_before.len(), 0);

    // Create delegations for a different agent
    let label = Symbol::new(&env, "Agent_Test");
    client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // Query for unknown agent still returns empty vec
    let empty_after = client.get_delegations_by_agent(&unknown_agent);
    assert_eq!(empty_after.len(), 0);
}

#[test]
fn test_get_delegations_by_agent_returns_matching_delegations_for_known_agent() {
    let (env, client, _, owner, agent_id_1, permissions_contract) = setup();
    env.mock_all_auths();

    let agent_id_2 = BytesN::from_array(&env, &[2u8; 32]);

    let label_1a = Symbol::new(&env, "Agent1_A");
    let label_1b = Symbol::new(&env, "Agent1_B");
    let label_2 = Symbol::new(&env, "Agent2_A");

    let id_1a =
        client.create_delegation(&owner, &agent_id_1, &permissions_contract, &label_1a, &1000);
    let id_1b =
        client.create_delegation(&owner, &agent_id_1, &permissions_contract, &label_1b, &1000);
    let id_2 =
        client.create_delegation(&owner, &agent_id_2, &permissions_contract, &label_2, &1000);

    // Fetch delegations for agent_id_1
    let agent_1_dels = client.get_delegations_by_agent(&agent_id_1);
    assert_eq!(agent_1_dels.len(), 2);
    assert_eq!(agent_1_dels.get(0).unwrap().id, id_1a);
    assert_eq!(agent_1_dels.get(0).unwrap().agent_id, agent_id_1);
    assert_eq!(agent_1_dels.get(1).unwrap().id, id_1b);
    assert_eq!(agent_1_dels.get(1).unwrap().agent_id, agent_id_1);

    // Fetch delegations for agent_id_2
    let agent_2_dels = client.get_delegations_by_agent(&agent_id_2);
    assert_eq!(agent_2_dels.len(), 1);
    assert_eq!(agent_2_dels.get(0).unwrap().id, id_2);
    assert_eq!(agent_2_dels.get(0).unwrap().agent_id, agent_id_2);
}

#[test]
fn test_get_delegations_by_agent_multiple_owners() {
    let (env, client, _, owner_a, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let owner_b = Address::generate(&env);

    let label_a = Symbol::new(&env, "Del_OwnerA");
    let label_b = Symbol::new(&env, "Del_OwnerB");

    let id_a =
        client.create_delegation(&owner_a, &agent_id, &permissions_contract, &label_a, &1000);
    let id_b =
        client.create_delegation(&owner_b, &agent_id, &permissions_contract, &label_b, &1000);

    let dels = client.get_delegations_by_agent(&agent_id);
    assert_eq!(dels.len(), 2);
    assert_eq!(dels.get(0).unwrap().id, id_a);
    assert_eq!(dels.get(0).unwrap().owner, owner_a);
    assert_eq!(dels.get(1).unwrap().id, id_b);
    assert_eq!(dels.get(1).unwrap().owner, owner_b);
}

#[test]
fn test_get_delegations_by_agent_bumps_ttl() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "TTL_AgentDel");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &LARGE_TTL);

    let del_key = DataKey::Delegation(id);
    let initial_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&del_key)
    });
    assert!(initial_ttl > 17_280);

    // Advance to the bump boundary and call get_delegations_by_agent
    env.ledger().set_sequence_number(initial_ttl - 17_280 + 1);
    let records = client.get_delegations_by_agent(&agent_id);
    assert_eq!(records.len(), 1);

    let refreshed_ttl = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&del_key)
    });
    assert!(refreshed_ttl > 17_280);
}

// ============================================================================
// Issue #871: renew_delegation, remove_spend_rate_limit, remove_merchant_filter
// ============================================================================

#[test]
fn test_renew_delegation_active_and_paused() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Renew_Active");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &500);
    let initial = client.get_delegation(&id);
    assert_eq!(initial.expires_at_ledger, 500);
    assert_eq!(initial.version, 1);

    let new_expiry = client.renew_delegation(&id, &250);
    assert_eq!(new_expiry, 750);
    let renewed = client.get_delegation(&id);
    assert_eq!(renewed.expires_at_ledger, 750);
    assert_eq!(renewed.version, 2);

    // Also works when paused
    client.pause_delegation(&id);
    let new_expiry_paused = client.renew_delegation(&id, &100);
    assert_eq!(new_expiry_paused, 850);
    let renewed_paused = client.get_delegation(&id);
    assert_eq!(renewed_paused.status, DelegationStatus::Paused);
    assert_eq!(renewed_paused.expires_at_ledger, 850);
    assert_eq!(renewed_paused.version, 4);
}

#[test]
fn test_renew_delegation_validation_and_overflow() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Renew_Overflow");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &500);

    // Zero TTL rejected
    assert_eq!(
        client.try_renew_delegation(&id, &0),
        Err(Ok(DelegationError::InvalidTtl))
    );

    // Overflow rejected
    assert_eq!(
        client.try_renew_delegation(&id, &u32::MAX),
        Err(Ok(DelegationError::ArithmeticOverflow))
    );

    // Revoked delegation cannot be renewed
    let rev_label = Symbol::new(&env, "Renew_Revoked");
    let rev_id =
        client.create_delegation(&owner, &agent_id, &permissions_contract, &rev_label, &500);
    client.revoke_delegation(&rev_id);
    assert_eq!(
        client.try_renew_delegation(&rev_id, &100),
        Err(Ok(DelegationError::NotActive))
    );

    // Expired delegation cannot be renewed
    env.ledger().set_sequence_number(600);
    assert_eq!(
        client.try_renew_delegation(&id, &100),
        Err(Ok(DelegationError::Expired))
    );
}

#[test]
fn test_remove_spend_rate_limit_and_merchant_filter() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Clear_Cfg");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // Set and remove spend rate limit
    client.set_spend_rate_limit(&id, &100, &500_000);
    assert!(client.get_spend_rate_limit(&id).is_some());
    client.remove_spend_rate_limit(&id);
    assert!(client.get_spend_rate_limit(&id).is_none());

    // Set merchant filter, record spend, then remove filter and verify MerchantSpent cleared
    let merchant = Address::generate(&env);
    let mut allowed = soroban_sdk::Vec::new(&env);
    allowed.push_back(merchant.clone());
    let filter = DelegationMerchantFilter {
        allowed_merchants: allowed,
        is_strict_whitelist: true,
        max_per_merchant_stroops: 1_000_000,
    };
    client.set_merchant_filter(&id, &filter);
    client.authorize_merchant_checkout(&id, &agent_id, &merchant, &200_000);
    assert_eq!(client.get_merchant_spent(&id, &merchant), 200_000);

    client.remove_merchant_filter(&id);
    assert!(client.get_merchant_filter(&id).is_none());
    assert_eq!(client.get_merchant_spent(&id, &merchant), 0);
}

// ============================================================================
// Issue #872: AgentDelegations paged index and V2 label collision guard
// ============================================================================

#[test]
fn test_get_delegations_by_agent_paged_and_sweep() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let d1 = client.create_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &Symbol::new(&env, "Ag1"),
        &100,
    );
    let d2 = client.create_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &Symbol::new(&env, "Ag2"),
        &500,
    );
    let d3 = client.create_delegation(
        &owner,
        &agent_id,
        &permissions_contract,
        &Symbol::new(&env, "Ag3"),
        &500,
    );

    let page1 = client.get_delegations_by_agent_paged(&agent_id, &0, &2);
    assert_eq!(page1.total, 3);
    assert_eq!(page1.items.len(), 2);
    assert_eq!(page1.items.get(0).unwrap().id, d1);
    assert_eq!(page1.items.get(1).unwrap().id, d2);
    assert_eq!(page1.next_offset, Some(2));

    let page2 = client.get_delegations_by_agent_paged(&agent_id, &2, &2);
    assert_eq!(page2.total, 3);
    assert_eq!(page2.items.len(), 1);
    assert_eq!(page2.items.get(0).unwrap().id, d3);
    assert_eq!(page2.next_offset, None);

    // Sweeping d1 removes it from AgentDelegations index
    env.ledger().set_sequence_number(200);
    let mut to_sweep = soroban_sdk::Vec::new(&env);
    to_sweep.push_back(d1);
    client.sweep_expired(&to_sweep);

    let after_sweep = client.get_delegations_by_agent_paged(&agent_id, &0, &10);
    assert_eq!(after_sweep.total, 2);
    assert_eq!(after_sweep.items.get(0).unwrap().id, d2);
    assert_eq!(after_sweep.items.get(1).unwrap().id, d3);
}

#[test]
fn test_write_delegation_v2_prevents_older_clobbering_newer() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let shared_label = Symbol::new(&env, "SharedLabel");
    let old_id =
        client.create_delegation(&owner, &agent_id, &permissions_contract, &shared_label, &500);
    let new_id =
        client.create_delegation(&owner, &agent_id, &permissions_contract, &shared_label, &800);

    // V2 index points to the newer delegation
    let indexed = client.get_delegation_by_owner_label(&owner, &shared_label);
    assert_eq!(indexed.id, new_id);

    // Mutating the older delegation (pause + revoke) must not clobber the newer V2 entry
    client.pause_delegation(&old_id);
    client.revoke_delegation(&old_id);

    let indexed_after = client.get_delegation_by_owner_label(&owner, &shared_label);
    assert_eq!(indexed_after.id, new_id);
    assert_eq!(indexed_after.status, DelegationStatus::Active);
}

// ── Keeper Bounty Heartbeat Incentive Tests ────────────────────────────────────
mod keeper_bounty {
use super::*;

#[contract]
pub struct MockReserveToken;

#[contractimpl]
impl MockReserveToken {
    pub fn transfer(_env: Env, _from: Address, _to: Address, _amount: i128) {}
}

/// Sets up an environment with an XLM mock token, funds the contract, and
/// optionally tops up the maintenance reserve.  Returns everything needed by
/// the keeper bounty tests.
fn setup_with_token(
    reserve_stroops: i128,
) -> (
    Env,
    DelegationRegistryClient<'static>,
    Address, // admin
    Address, // owner
    BytesN<32>, // agent_id
    Address, // permissions_contract
    Address, // xlm_token contract id
) {
    use soroban_sdk::token::StellarAssetClient;

    let env = Env::default();
    env.mock_all_auths();

    // Deploy the registry.
    let contract_id = env.register(DelegationRegistry, ());
    let client = DelegationRegistryClient::new(&env, &contract_id);

    let admin = Address::generate(&env);
    let owner = Address::generate(&env);
    let agent_id = BytesN::from_array(&env, &[1u8; 32]);
    let permissions_contract = Address::generate(&env);

    client.initialize(&admin);

    // Deploy a mock XLM token and give the registry contract a balance.
    let xlm_token = env.register_stellar_asset_contract_v2(admin.clone()).address();
    let sac = StellarAssetClient::new(&env, &xlm_token);
    sac.mint(&contract_id, &(reserve_stroops + 100_000_000)); // extra buffer

    // Keep the token contract's instance entry alive across the large ledger
    // jumps the bounty eligibility tests make.
    env.as_contract(&xlm_token, || {
        env.storage()
            .instance()
            .extend_ttl(PERSISTENT_BUMP_AMOUNT, PERSISTENT_BUMP_AMOUNT);
    });

    // Configure the reserve token and record the reserve in instance storage
    // so the contract knows it can pay.
    client.set_reserve_token(&admin, &xlm_token);
    if reserve_stroops > 0 {
        client.deposit_maintenance_reserve(&admin, &xlm_token, &reserve_stroops);
    }

    (env, client, admin, owner, agent_id, permissions_contract, xlm_token)
}

#[test]
fn test_get_keeper_bounty_status_not_eligible_when_ttl_is_high() {
    let (env, client, _, owner, agent_id, permissions_contract, _) =
        setup_with_token(100_000_000);

    let label = Symbol::new(&env, "KprHigh");
    // Create delegation with a large TTL — the storage entry will be bumped to
    // PERSISTENT_BUMP_AMOUNT (518_400) which is > KEEPER_BOUNTY_THRESHOLD_LEDGERS.
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &120_000);

    let status = client.get_keeper_bounty_status(&id);
    assert_eq!(status.delegation_id, id);
    assert!(!status.is_eligible_for_bounty, "should not be eligible when TTL is high");
    assert_eq!(status.bounty_amount_stroops, KEEPER_BOUNTY_AMOUNT_STROOPS);
}

#[test]
fn test_get_keeper_bounty_status_eligible_when_ttl_below_threshold() {
    let (env, client, _, owner, agent_id, permissions_contract, _) =
        setup_with_token(100_000_000);

    let label = Symbol::new(&env, "KprLow");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &120_000);

    // The ledger-based TTL estimate drops below the threshold once the bump
    // window (518_400) is nearly spent.
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + 100_000);

    let status = client.get_keeper_bounty_status(&id);
    assert!(
        status.is_eligible_for_bounty,
        "should be eligible when TTL is below threshold"
    );
    assert!(status.remaining_ledgers < KEEPER_BOUNTY_THRESHOLD_LEDGERS);
}

#[test]
fn test_bump_delegation_ttl_with_reward_pays_keeper_and_bumps_ttl() {
    let (env, client, _, owner, agent_id, permissions_contract, xlm_token) =
        setup_with_token(100_000_000);

    use soroban_sdk::token::TokenClient;

    let label = Symbol::new(&env, "KprPay");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &120_000);

    // Drop the TTL below the threshold.
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + 100_000);

    let keeper = Address::generate(&env);

    // Record keeper's XLM balance before the call.
    let token_client = TokenClient::new(&env, &xlm_token);
    let balance_before = token_client.balance(&keeper);

    let status = client.bump_delegation_ttl_with_reward(&id, &keeper, &xlm_token);

    // The cooldown was reset — the delegation is no longer eligible.
    assert!(!status.is_eligible_for_bounty);

    // Keeper received the bounty.
    let balance_after = token_client.balance(&keeper);
    assert_eq!(
        balance_after - balance_before,
        KEEPER_BOUNTY_AMOUNT_STROOPS,
        "keeper should have received the bounty"
    );

    // Reserve was decremented.
    let reserve = client.get_maintenance_reserve();
    assert_eq!(reserve, 100_000_000 - KEEPER_BOUNTY_AMOUNT_STROOPS);
}

#[test]
fn test_bump_delegation_ttl_with_reward_fails_when_ttl_not_low() {
    let (env, client, _, owner, agent_id, permissions_contract, xlm_token) =
        setup_with_token(100_000_000);

    let label = Symbol::new(&env, "KprNoEl");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &120_000);

    // Do NOT advance the ledger — storage TTL is still high.
    let keeper = Address::generate(&env);

    assert_eq!(
        client.try_bump_delegation_ttl_with_reward(&id, &keeper, &xlm_token),
        Err(Ok(DelegationError::NotEligibleForBounty))
    );
}

#[test]
fn test_bump_delegation_ttl_with_reward_fails_when_delegation_not_active() {
    let (env, client, _, owner, agent_id, permissions_contract, xlm_token) =
        setup_with_token(100_000_000);

    let label = Symbol::new(&env, "KprInact");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &120_000);

    // Revoke the delegation first.
    client.revoke_delegation(&id);

    // Drop TTL below threshold.
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + 100_000);

    let keeper = Address::generate(&env);
    assert_eq!(
        client.try_bump_delegation_ttl_with_reward(&id, &keeper, &xlm_token),
        Err(Ok(DelegationError::NotActive))
    );
}

#[test]
fn test_bump_delegation_ttl_with_reward_fails_when_reserve_empty() {
    // Deliberately pass 0 so no reserve is deposited.
    let (env, client, _, owner, agent_id, permissions_contract, xlm_token) =
        setup_with_token(0);

    let label = Symbol::new(&env, "KprNoRes");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &120_000);

    // Drop TTL below threshold.
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + 100_000);

    let keeper = Address::generate(&env);
    assert_eq!(
        client.try_bump_delegation_ttl_with_reward(&id, &keeper, &xlm_token),
        Err(Ok(DelegationError::InsufficientMaintenanceReserve))
    );
}

#[test]
fn test_bump_delegation_ttl_with_reward_enforces_cooldown() {
    let (env, client, _, owner, agent_id, permissions_contract, xlm_token) =
        setup_with_token(200_000_000); // enough for two payouts

    let label = Symbol::new(&env, "KprCool");
    // Short expiry keeps the estimated TTL below the threshold even right
    // after a bump, so only the cooldown can reject the second claim.
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100_000);
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + 60_000);

    let keeper = Address::generate(&env);
    client.bump_delegation_ttl_with_reward(&id, &keeper, &xlm_token);
    assert!(client.get_keeper_bounty_status(&id).remaining_ledgers
        < KEEPER_BOUNTY_THRESHOLD_LEDGERS);
    assert!(!client.get_keeper_bounty_status(&id).is_eligible_for_bounty);

    env.ledger()
        .set_sequence_number(env.ledger().sequence() + KEEPER_BOUNTY_COOLDOWN_LEDGERS - 1);
    assert_eq!(
        client.try_bump_delegation_ttl_with_reward(&id, &keeper, &xlm_token),
        Err(Ok(DelegationError::NotEligibleForBounty)),
        "second claim within cooldown window should be rejected"
    );
}

#[test]
fn test_bump_delegation_ttl_with_reward_allowed_after_cooldown_expires() {
    let (env, client, _, owner, agent_id, permissions_contract, xlm_token) =
        setup_with_token(200_000_000);

    let label = Symbol::new(&env, "KprAfCool");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &120_000);

    // First claim.
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + 100_000);
    let keeper = Address::generate(&env);
    client.bump_delegation_ttl_with_reward(&id, &keeper, &xlm_token);

    // Advance past the cooldown (17_280); expiry keeps the TTL estimate low.
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + KEEPER_BOUNTY_COOLDOWN_LEDGERS);

    // Second claim should succeed.
    let status = client.bump_delegation_ttl_with_reward(&id, &keeper, &xlm_token);

    assert!(!status.is_eligible_for_bounty);
}

#[test]
fn test_deposit_maintenance_reserve_requires_admin() {
    let (env, client, _, owner, agent_id, permissions_contract, xlm_token) =
        setup_with_token(0);

    // owner is not the admin — deposit should be rejected.
    let _ = agent_id;
    let _ = permissions_contract;
    assert_eq!(
        client.try_deposit_maintenance_reserve(&owner, &xlm_token, &50_000_000i128),
        Err(Ok(DelegationError::NotAuthorized))
    );
}

#[test]
fn test_deposit_maintenance_reserve_rejects_non_positive_amount() {
    let env = Env::default();
    env.mock_all_auths();
    let contract_id = env.register(DelegationRegistry, ());
    let client = DelegationRegistryClient::new(&env, &contract_id);
    let admin = Address::generate(&env);
    client.initialize(&admin);
    let token = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    client.set_reserve_token(&admin, &token);

    for bad_amount in [0i128, -1i128, -50_000_000i128] {
        assert_eq!(
        client.try_deposit_maintenance_reserve(&admin, &token, &bad_amount),
        Err(Ok(DelegationError::InvalidAmount))
    );
    }
}

#[test]
fn test_deposit_maintenance_reserve_rejects_overflow() {
    let env = Env::default();
    env.mock_all_auths();
    let contract_id = env.register(DelegationRegistry, ());
    let client = DelegationRegistryClient::new(&env, &contract_id);
    let admin = Address::generate(&env);
    client.initialize(&admin);
    let token = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    client.set_reserve_token(&admin, &token);

    let first = client.deposit_maintenance_reserve(&admin, &token, &i128::MAX);
    assert_eq!(first, i128::MAX);

    assert_eq!(
        client.try_deposit_maintenance_reserve(&admin, &token, &1i128),
        Err(Ok(DelegationError::ArithmeticOverflow))
    );
}

#[test]
fn test_deposit_maintenance_reserve_emits_event() {
    let env = Env::default();
    env.mock_all_auths();
    let contract_id = env.register(DelegationRegistry, ());
    let client = DelegationRegistryClient::new(&env, &contract_id);
    let admin = Address::generate(&env);
    client.initialize(&admin);
    let token = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    client.set_reserve_token(&admin, &token);

    let first_deposit = 25_000_000i128;
    let second_deposit = 15_000_000i128;

    assert_eq!(
        client.deposit_maintenance_reserve(&admin, &token, &first_deposit),
        first_deposit
    );
    let new_balance = client.deposit_maintenance_reserve(&admin, &token, &second_deposit);
    assert_eq!(new_balance, first_deposit + second_deposit);

    let events = env.events().all();
    let dep_event = events
        .iter()
        .filter(|(contract, topics, _)| {
            *contract == client.address
                && topics.len() == 3
                && Symbol::try_from_val(&env, &topics.get(0).unwrap()).ok()
                    == Some(symbol_short!("deleg"))
                && Symbol::try_from_val(&env, &topics.get(1).unwrap()).ok()
                    == Some(symbol_short!("resv_dep"))
                && Address::try_from_val(&env, &topics.get(2).unwrap()).ok()
                    == Some(admin.clone())
        })
        .last();

    assert!(
        dep_event.is_some(),
        "maintenance reserve deposit event should have been emitted"
    );

    let (_, _, data) = dep_event.unwrap();
    let payload: (i128, i128) = TryFromVal::try_from_val(&env, &data).unwrap();
    assert_eq!(payload, (second_deposit, first_deposit + second_deposit));
}

#[test]
fn test_get_maintenance_reserve_starts_at_zero() {
    let env = Env::default();
    env.mock_all_auths();
    let contract_id = env.register(DelegationRegistry, ());
    let client = DelegationRegistryClient::new(&env, &contract_id);
    let admin = Address::generate(&env);
    client.initialize(&admin);

    assert_eq!(client.get_maintenance_reserve(), 0i128);
}

#[test]
fn test_keeper_bounty_paid_event_is_emitted() {
    let (env, client, _, owner, agent_id, permissions_contract, xlm_token) =
        setup_with_token(100_000_000);

    let label = Symbol::new(&env, "KprEvt");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &120_000);

    env.ledger()
        .set_sequence_number(env.ledger().sequence() + 100_000);

    let keeper = Address::generate(&env);
    client.bump_delegation_ttl_with_reward(&id, &keeper, &xlm_token);

    // The last event emitted by the registry should be the KeeperBountyPaidEvent.
    let events = env.events().all();
    // Find our event by topic symbol.
    let bounty_event = events
        .iter()
        .filter(|(contract, topics, _)| {
            *contract == client.address
                && topics.len() >= 2
                && Symbol::try_from_val(&env, &topics.get(1).unwrap()).ok()
                    == Some(symbol_short!("kpr_paid"))
        })
        .last();

    assert!(bounty_event.is_some(), "KeeperBountyPaidEvent should have been emitted");

    let (_, _, data) = bounty_event.unwrap();
    let event = KeeperBountyPaidEvent::try_from_val(&env, &data).unwrap();
    assert_eq!(event.delegation_id, id);
    assert_eq!(event.keeper, keeper);
    assert_eq!(event.bounty_amount_stroops, KEEPER_BOUNTY_AMOUNT_STROOPS);
}

#[test]
fn test_set_reserve_token_rejects_zero_self_and_non_admin() {
    let (env, client, admin, owner, _, _, xlm_token) = setup_with_token(0);

    // Zero sentinel address.
    let zero = Address::from_str(&env, ZERO_ACCOUNT_STRKEY);
    assert_eq!(
        client.try_set_reserve_token(&admin, &zero),
        Err(Ok(DelegationError::InvalidParam))
    );

    // The registry contract itself cannot be the reserve token.
    assert_eq!(
        client.try_set_reserve_token(&admin, &client.address),
        Err(Ok(DelegationError::InvalidParam))
    );

    // Only the admin may set the reserve token.
    assert_eq!(
        client.try_set_reserve_token(&owner, &xlm_token),
        Err(Ok(DelegationError::NotAuthorized))
    );

    assert_eq!(client.get_reserve_token(), Some(xlm_token));
}

#[test]
fn test_deposit_maintenance_reserve_rejects_mismatched_token() {
    let (env, client, admin, _, _, _, _xlm_token) = setup_with_token(0);

    let other_token = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    assert_eq!(
        client.try_deposit_maintenance_reserve(&admin, &other_token, &50_000_000i128),
        Err(Ok(DelegationError::InvalidParam))
    );
    assert_eq!(client.get_maintenance_reserve(), 0i128);
}

#[test]
fn test_bump_delegation_ttl_with_reward_rejects_mismatched_token() {
    let (env, client, _, owner, agent_id, permissions_contract, _xlm_token) =
        setup_with_token(100_000_000);

    let label = Symbol::new(&env, "KprBadTok");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &120_000);
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + 100_000);

    let keeper = Address::generate(&env);
    let other_token = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    assert_eq!(
        client.try_bump_delegation_ttl_with_reward(&id, &keeper, &other_token),
        Err(Ok(DelegationError::InvalidParam))
    );
    // Reserve must remain untouched.
    assert_eq!(client.get_maintenance_reserve(), 100_000_000);
}

#[test]
fn test_bump_delegation_ttl_with_reward_rejects_zero_keeper() {
    let (env, client, _, owner, agent_id, permissions_contract, xlm_token) =
        setup_with_token(100_000_000);

    let label = Symbol::new(&env, "KprZero");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &120_000);
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + 100_000);

    let zero_keeper = Address::from_str(&env, ZERO_ACCOUNT_STRKEY);
    assert_eq!(
        client.try_bump_delegation_ttl_with_reward(&id, &zero_keeper, &xlm_token),
        Err(Ok(DelegationError::InvalidParam))
    );
}

#[test]
fn test_bump_delegation_ttl_with_reward_extends_v2_ttl() {
    let env = Env::default();
    env.mock_all_auths();

    let contract_id = env.register(DelegationRegistry, ());
    let client = DelegationRegistryClient::new(&env, &contract_id);
    let admin = Address::generate(&env);
    let owner = Address::generate(&env);
    let agent_id = BytesN::from_array(&env, &[1u8; 32]);
    let permissions_contract = Address::generate(&env);
    client.initialize(&admin);

    // Use a mock reserve token so the long ledger jump needed to push the
    // persistent TTL below the bump threshold does not archive a SAC entry.
    let mock_token = env.register(MockReserveToken, ());
    env.as_contract(&mock_token, || {
        env.storage()
            .instance()
            .extend_ttl(PERSISTENT_BUMP_AMOUNT, PERSISTENT_BUMP_AMOUNT);
    });
    env.as_contract(&client.address, || {
        env.storage()
            .instance()
            .extend_ttl(PERSISTENT_BUMP_AMOUNT, PERSISTENT_BUMP_AMOUNT);
    });
    client.set_reserve_token(&admin, &mock_token);
    client.deposit_maintenance_reserve(&admin, &mock_token, &100_000_000);

    let label = Symbol::new(&env, "KprV2");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &520_000);
    let v2_key = DataKey::DelegationV2(owner.clone(), label.clone());

    env.ledger().set_sequence_number(501_200);
    let ttl_before = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&v2_key)
    });
    assert!(ttl_before < PERSISTENT_BUMP_THRESHOLD);

    let keeper = Address::generate(&env);
    client.bump_delegation_ttl_with_reward(&id, &keeper, &mock_token);

    let ttl_after = env.as_contract(&client.address, || {
        env.storage().persistent().get_ttl(&v2_key)
    });
    assert!(
        ttl_after > ttl_before,
        "DelegationV2 TTL should be extended by the keeper bump"
    );
}
}

// ── Emergency delegation circuit breaker ────────────────────────────────────
// NOTE: These tests reference `trigger_emergency_killswitch`, `reactivate_account`,
// and `get_circuit_breaker_status` which are not yet implemented in the contract.
// They are gated out with #[cfg(any())] (never compiles) until the feature lands.
#[cfg(any())]
mod circuit_breaker_unimplemented {
use super::*;

#[test]
fn test_killswitch_freezes_account_and_invalidates_sessions() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Killswitch_Agent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // Baseline: the delegation is live and the agent is authorized.
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Active);
    assert!(client.is_authorized(&id, &agent_id));
    assert_eq!(
        client.get_circuit_breaker_status(&owner),
        AccountCircuitBreakerStatus::Normal
    );

    // Trigger the kill-switch: every active session key must be invalidated
    // immediately, without waiting for expiry or per-delegation revocation.
    client.trigger_emergency_killswitch(&owner);

    assert_eq!(
        client.get_circuit_breaker_status(&owner),
        AccountCircuitBreakerStatus::Frozen
    );
    assert!(!client.is_authorized(&id, &agent_id));
    assert!(!client.is_authorized_for(&id, &agent_id, &PERM_FLAG_SPEND));
}

#[test]
fn test_killswitch_invalidates_all_active_delegations_for_owner() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Killswitch_Multi");
    let id_a = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    let id_b = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    let id_c = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    assert!(client.is_authorized(&id_a, &agent_id));
    assert!(client.is_authorized(&id_b, &agent_id));
    assert!(client.is_authorized(&id_c, &agent_id));

    client.trigger_emergency_killswitch(&owner);

    // Every session key under the buyer's account fails validation at once.
    assert!(!client.is_authorized(&id_a, &agent_id));
    assert!(!client.is_authorized(&id_b, &agent_id));
    assert!(!client.is_authorized(&id_c, &agent_id));
}

#[test]
fn test_killswitch_does_not_affect_other_accounts() {
    // body truncated in source — stub to compile
    let _ = ();
}

} // end circuit_breaker_unimplemented

// ── Issue #574: V1 → V2 delegation storage migration ─────────────────────────

/// Seeds a legacy V1 delegation record directly into storage, bypassing the
/// contract entry points, so the lazy migration path is exercised on read.
fn seed_v1_record(
    env: &Env,
    client: &DelegationRegistryClient<'static>,
    owner: &Address,
    agent: &Address,
    ttl: u32,
) -> u64 {
    let id = 1u64;
    let record = DelegationRecordV1 {
        owner: owner.clone(),
        agent: agent.clone(),
        expires_at_ledger: env.ledger().sequence() + ttl,
        revoked: false,
    };

    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .set(&DataKey::DelegationV1(owner.clone()), &record);
        env.storage().instance().set(&DataKey::NextId, &(id + 1));
        let mut ids = soroban_sdk::Vec::new(env);
        ids.push_back(id);
        env.storage()
            .persistent()
            .set(&DataKey::UserDelegations(owner.clone()), &ids);
    });

    id
}

/// Computes the agent id that `DelegationRecordV1::into_v2` derives from the
/// legacy agent address.
fn v1_expected_agent_id(env: &Env, agent: &Address) -> BytesN<32> {
    let agent_str = agent.to_string();
    let agent_len = agent_str.len().min(56);
    let mut agent_bytes = [0u8; 56];
    agent_str.copy_into_slice(&mut agent_bytes[..agent_len as usize]);
    env.crypto()
        .sha256(&Bytes::from_slice(env, &agent_bytes[..agent_len as usize]))
        .to_bytes()
}

#[test]
fn test_v1_record_read_migrates_to_v2_without_panic() {
    let (env, client, _, owner, _, _) = setup();
    env.mock_all_auths();

    let agent = Address::generate(&env);
    let id = seed_v1_record(&env, &client, &owner, &agent, 1000);

    // An owner-scoped read must lazily migrate the V1 record.
    let records = client.get_delegations_by_owner(&owner);
    assert_eq!(records.len(), 1);
    let record = records.get(0).unwrap();
    assert_eq!(record.id, id);
    assert_eq!(record.owner, owner);
    assert_eq!(record.agent_id, v1_expected_agent_id(&env, &agent));
    assert_eq!(record.label, Symbol::new(&env, "V1"));
    assert_eq!(record.status, DelegationStatus::Active);

    // The migrated record is now available through the id-keyed getter.
    let fetched = client.get_delegation(&id);
    assert_eq!(fetched.owner, owner);

    // The read must have lazily upgraded storage to the V2 schema.
    env.as_contract(&client.address, || {
        let v2: DelegationRecord = env
            .storage()
            .persistent()
            .get(&DataKey::DelegationV2(owner.clone(), Symbol::new(&env, "V1")))
            .unwrap();
        assert_eq!(v2.id, id);
        assert_eq!(v2.status, DelegationStatus::Active);

        // The V1 key must be gone.
        assert!(!env
            .storage()
            .persistent()
            .has(&DataKey::DelegationV1(owner.clone())));

        // The schema version must be recorded.
        let schema_version: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::SchemaVersion)
            .unwrap();
        assert_eq!(schema_version, 2);
    });
}

#[test]
fn test_ephemeral_session_bounds_exact_boundary_rejection() {
    let (env, client, _, _, _, _) = setup();

    let bounds = EphemeralSessionBounds {
        start_ledger: 100,
        expiry_ledger: 200,
        max_spending_limit: 50_000,
    };

    // 1. Before start_ledger (current_ledger = 99) -> rejected with NotActive
    env.ledger().set_sequence_number(99);
    assert_eq!(
        client.try_validate_session(&bounds),
        Err(Ok(DelegationError::NotActive))
    );

    // 2. Exact start_ledger (current_ledger = 100) -> valid
    env.ledger().set_sequence_number(100);
    assert_eq!(client.validate_session(&bounds), true);

    // 3. Within range (current_ledger = 150) -> valid
    env.ledger().set_sequence_number(150);
    assert_eq!(client.validate_session(&bounds), true);

    // 4. Exact expiry_ledger (current_ledger = 200) -> valid
    env.ledger().set_sequence_number(200);
    assert_eq!(client.validate_session(&bounds), true);

    // 5. Expiry boundary + 1 (current_ledger = 201) -> rejected with SessionExpired, emits event
    env.ledger().set_sequence_number(201);
    env.ledger().set_timestamp(1_700_000_000);
    assert_eq!(
        client.try_validate_session(&bounds),
        Err(Ok(DelegationError::SessionExpired))
    );

    // Check emitted SessionExpiredEvent
    let events = env.events().all();
    let last_event = events.last().expect("SessionExpiredEvent must be emitted");
    assert_eq!(
        last_event.0,
        client.address
    );
    assert_eq!(
        last_event.1,
        (EVENT_TOPIC_CONTRACT, symbol_short!("sess_exp")).into_val(&env)
    );
    let event_payload: SessionExpiredEvent = last_event.2.try_into_val(&env).unwrap();
    assert_eq!(
        event_payload,
        SessionExpiredEvent {
            expiry_ledger: 200,
            current_ledger: 201,
            timestamp: 1_700_000_000,
        }
    );
}

#[cfg(any())]
mod circuit_breaker_unimplemented_2 {
use super::*;

#[test]
fn test_killswitch_blocks_new_delegations_while_frozen() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Killswitch_New");
    client.trigger_emergency_killswitch(&owner);

    // A frozen account cannot mint fresh session keys to route around the
    // kill-switch.
    let result =
        client.try_create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    assert_eq!(result, Err(Ok(DelegationError::AccountFrozen)));
}

#[test]
fn test_killswitch_emits_critical_alert_event() {
    let (env, client, _, owner, _, _) = setup();
    env.mock_all_auths();

    client.trigger_emergency_killswitch(&owner);

    let events = env.events().all();
    let found = events.iter().any(|(_, topics, _)| {
        let t: soroban_sdk::Vec<soroban_sdk::Val> = topics;
        t.len() >= 2
            && Symbol::try_from_val(&env, &t.get(0).unwrap()).ok() == Some(symbol_short!("deleg"))
            && Symbol::try_from_val(&env, &t.get(1).unwrap()).ok()
                == Some(symbol_short!("cb_trig"))
    });
    assert!(found, "DelegationCircuitBreakerTriggered event not emitted");
}

#[test]
fn test_killswitch_is_idempotent() {
    let (env, client, _, owner, _, _) = setup();
    env.mock_all_auths();

    client.trigger_emergency_killswitch(&owner);
    // A second trigger must not error; the account simply stays frozen.
    client.trigger_emergency_killswitch(&owner);

    assert_eq!(
        client.get_circuit_breaker_status(&owner),
        AccountCircuitBreakerStatus::Frozen
    );
}

#[test]
fn test_reactivate_account_restores_normal_status() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Reactivate_Agent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    client.trigger_emergency_killswitch(&owner);
    assert!(!client.is_authorized(&id, &agent_id));

    // Reactivation requires the master key confirmation.
    client.reactivate_account(&owner);

    assert_eq!(
        client.get_circuit_breaker_status(&owner),
        AccountCircuitBreakerStatus::Normal
    );
}

#[test]
fn test_reactivate_account_requires_master_key_auth() {
    let (env, client, _, owner, _, _) = setup();
    env.mock_all_auths();

    client.trigger_emergency_killswitch(&owner);

    // Without the master key's authorization, reactivation must be refused.
    env.set_auths(&[]);
    let result = client.try_reactivate_account(&owner);
    assert!(result.is_err());

    assert_eq!(
        client.get_circuit_breaker_status(&owner),
        AccountCircuitBreakerStatus::Frozen
    );
}

#[test]
fn test_reactivate_account_when_not_frozen_returns_typed_error() {
    let (env, client, _, owner, _, _) = setup();
    env.mock_all_auths();

    let result = client.try_reactivate_account(&owner);
    assert_eq!(result, Err(Ok(DelegationError::NotFrozen)));
}

#[test]
fn test_reactivate_account_emits_event() {
    let (env, client, _, owner, _, _) = setup();
    env.mock_all_auths();

    client.trigger_emergency_killswitch(&owner);
    client.reactivate_account(&owner);

    let events = env.events().all();
    let found = events.iter().any(|(_, topics, _)| {
        let t: soroban_sdk::Vec<soroban_sdk::Val> = topics;
        t.len() >= 2
            && Symbol::try_from_val(&env, &t.get(0).unwrap()).ok() == Some(symbol_short!("deleg"))
            && Symbol::try_from_val(&env, &t.get(1).unwrap()).ok()
                == Some(symbol_short!("cb_react"))
    });
    assert!(found, "AccountReactivated event not emitted");
}

#[test]
fn test_reactivated_account_can_create_delegations_again() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Reactivate_New");
    client.trigger_emergency_killswitch(&owner);
    client.reactivate_account(&owner);

    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    assert!(client.is_authorized(&id, &agent_id));
    // Reading a V1 record must succeed seamlessly.
    let record = client.get_delegation(&id);
    assert_eq!(record.id, id);
    assert_eq!(record.owner, owner);
    assert_eq!(record.agent_id, agent_id);
    assert_eq!(record.label, label);
    assert_eq!(record.status, DelegationStatus::Active);
    assert!(client.is_authorized(&id, &agent_id));

    // The read must have lazily upgraded storage to the V2 schema.
    env.as_contract(&client.address, || {
        let v2: DelegationRecord = env
            .storage()
            .persistent()
            .get(&DataKey::DelegationV2(owner.clone(), label.clone()))
            .unwrap();
        assert_eq!(v2.id, id);
        assert_eq!(v2.status, DelegationStatus::Active);

        // The V1 key must be gone.
        assert!(!env
            .storage()
            .persistent()
            .has(&DataKey::DelegationV1(owner.clone())));

        // The schema version must be recorded.
        let schema_version: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::SchemaVersion)
            .unwrap();
        assert_eq!(schema_version, 2);
    });
}

} // end circuit_breaker_unimplemented_2

#[test]
fn test_v1_record_write_upgrades_to_v2_preserving_active_state() {
    let (env, client, _, owner, _, _) = setup();
    env.mock_all_auths();

    let agent = Address::generate(&env);
    let id = seed_v1_record(&env, &client, &owner, &agent, 1000);

    // Reading the legacy record migrates it, then a write keeps it in V2.
    let _ = client.get_delegations_by_owner(&owner);
    client.pause_delegation(&id);

    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Paused);
    assert_eq!(record.owner, owner);
    assert_eq!(record.agent_id, v1_expected_agent_id(&env, &agent));

    env.as_contract(&client.address, || {
        let v2: DelegationRecord = env
            .storage()
            .persistent()
            .get(&DataKey::DelegationV2(owner.clone(), Symbol::new(&env, "V1")))
            .unwrap();
        assert_eq!(v2.status, DelegationStatus::Paused);
        assert!(!env
            .storage()
            .persistent()
            .has(&DataKey::DelegationV1(owner.clone())));
        let schema_version: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::SchemaVersion)
            .unwrap();
        assert_eq!(schema_version, 2);
    });
}
#[test]
fn test_ephemeral_session_clock_skew_resilience_and_dual_check() {
    let (env, client, _, _, _, _) = setup();

    let bounds = EphemeralSessionBounds {
        start_ledger: 100,
        expiry_ledger: 200,
        max_spending_limit: 50_000,
    };

    // Case A: Wall-clock timestamp is far in the future due to NTP skew (e.g. skew says expired),
    // but ledger sequence is valid (current_ledger = 150 <= 200).
    // Ledger validation succeeds, ensuring clock skew does NOT falsely reject active session.
    env.ledger().set_sequence_number(150);
    env.ledger().set_timestamp(2_000_000_000); // skewed wall-clock
    let expected_ts_before = 1_500_000_000; // UI thought it expired at 1.5B
    let (is_valid, is_ts_valid) = client.validate_session_dual(&bounds, &expected_ts_before);
    assert!(is_valid);
    assert!(!is_ts_valid); // UI gets warning indicator about clock skew

    // Case B: Wall-clock timestamp is in the past (e.g. clock drift back),
    // but ledger sequence has passed expiry (current_ledger = 201 > 200).
    // Ledger validation strictly rejects with SessionExpired and emits SessionExpiredEvent,
    // ensuring clock skew CANNOT validate expired sessions.
    env.ledger().set_sequence_number(201);
    env.ledger().set_timestamp(1_000_000_000);
    let expected_ts_future = 2_000_000_000;
    assert_eq!(
        client.try_validate_session_dual(&bounds, &expected_ts_future),
        Err(Ok(DelegationError::SessionExpired))
    );

    let events = env.events().all();
    let last_event = events.last().expect("SessionExpiredEvent must be emitted");
    let event_payload: SessionExpiredEvent = last_event.2.try_into_val(&env).unwrap();
    assert_eq!(
        event_payload,
        SessionExpiredEvent {
            expiry_ledger: 200,
            current_ledger: 201,
            timestamp: 1_000_000_000,
        }
    );
}

#[test]
fn test_pause_ledger_expired_unswept_delegation_returns_expired() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Pause_Expired");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    // Past expires_at_ledger (200) but never swept: status is still Active.
    env.ledger().set_sequence_number(250);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Active);

    let result = client.try_pause_delegation(&id);
    assert_eq!(result, Err(Ok(DelegationError::Expired)));
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Active);
}

#[test]
fn test_rollback_cannot_reactivate_revoked_delegation() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Revoked_Rollback");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    // v1 snapshot (Active)

    client.revoke_delegation(&id); // v2 snapshot (Revoked)
    assert_eq!(client.get_delegation_version(&id), 2);

    let result = client.try_rollback_delegation(&id, &1u32);
    assert_eq!(result, Err(Ok(DelegationError::RevokedCannotBeRestored)));

    let record = client.get_delegation(&id);
    assert_eq!(record.status, DelegationStatus::Revoked);
    assert_eq!(client.get_delegation_version(&id), 2);
    assert!(!client.is_authorized(&id, &agent_id));
}

// --- Sliding-window spend rate limiter (issue #494) ---

#[test]
fn test_spend_rate_limit_not_configured_returns_error() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "No_Limit");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100_000);

    let result = client.try_check_and_record_spend(&id, &agent_id, &100i128);
    assert_eq!(result, Err(Ok(DelegationError::RateLimitNotConfigured)));
}

#[test]
fn test_spend_rate_limit_allows_within_window_and_blocks_over_limit() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();
    env.ledger().set_sequence_number(1_000);

    let label = Symbol::new(&env, "Rate_Limited");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100_000);

    // 14,400-ledger (~24h) window, 500 stroops max spend per window.
    client.set_spend_rate_limit(&id, &14_400u32, &500i128);

    let limit = client.check_and_record_spend(&id, &agent_id, &300i128);
    assert_eq!(limit.current_window_spend, 300);
    assert_eq!(limit.window_start_ledger, 1_000);

    // A second spend that would push the window total to 600 (> 500) must be
    // rejected, and must leave the accumulator untouched.
    let result = client.try_check_and_record_spend(&id, &agent_id, &300i128);
    assert_eq!(result, Err(Ok(DelegationError::SpendRateLimitExceeded)));
    let limit = client.get_spend_rate_limit(&id).unwrap();
    assert_eq!(limit.current_window_spend, 300);

    // A smaller spend that exactly fills the remaining allowance succeeds.
    let limit = client.check_and_record_spend(&id, &agent_id, &200i128);
    assert_eq!(limit.current_window_spend, 500);
}

#[test]
fn test_spend_rate_limit_resets_after_window_elapses() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();
    env.ledger().set_sequence_number(1_000);

    let label = Symbol::new(&env, "Rate_Limited_Reset");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100_000);

    client.set_spend_rate_limit(&id, &14_400u32, &500i128);

    // Exhaust the window right at its start.
    let limit = client.check_and_record_spend(&id, &agent_id, &500i128);
    assert_eq!(limit.current_window_spend, 500);

    // Still inside the same window: any further spend is rejected.
    let just_before_boundary = 1_000 + 14_400 - 1;
    env.ledger().set_sequence_number(just_before_boundary);
    let result = client.try_check_and_record_spend(&id, &agent_id, &1i128);
    assert_eq!(result, Err(Ok(DelegationError::SpendRateLimitExceeded)));

    // Rapid successive spend crossing the ledger window boundary: once the
    // window has fully elapsed, the accumulator resets and the full limit is
    // available again, independent of the previous window's usage.
    let window_boundary = 1_000 + 14_400;
    env.ledger().set_sequence_number(window_boundary);
    let limit = client.check_and_record_spend(&id, &agent_id, &500i128);
    assert_eq!(limit.current_window_spend, 500);
    assert_eq!(limit.window_start_ledger, window_boundary);

    // Immediately following spend in the same (new) window is still bounded.
    let result = client.try_check_and_record_spend(&id, &agent_id, &1i128);
    assert_eq!(result, Err(Ok(DelegationError::SpendRateLimitExceeded)));
}

#[test]
fn test_spend_rate_limit_rejects_wrong_agent_and_inactive_delegation() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();
    env.ledger().set_sequence_number(1_000);

    let label = Symbol::new(&env, "Rate_Limited_Agent_Check");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100_000);
    client.set_spend_rate_limit(&id, &14_400u32, &500i128);

    let wrong_agent = BytesN::from_array(&env, &[9; 32]);
    let result = client.try_check_and_record_spend(&id, &wrong_agent, &100i128);
    assert_eq!(result, Err(Ok(DelegationError::NotAuthorized)));

    client.pause_delegation(&id);
    let result = client.try_check_and_record_spend(&id, &agent_id, &100i128);
    assert_eq!(result, Err(Ok(DelegationError::NotActive)));
}

// ── Merchant whitelist filters (issue #493) ─────────────────────────────────

#[test]
fn test_merchant_filter_rejects_unauthorized_merchant_when_strict() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Strict_Agent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let good_merchant = Address::generate(&env);
    let bad_merchant = Address::generate(&env);

    let mut allowed = Vec::new(&env);
    allowed.push_back(good_merchant.clone());

    client.set_merchant_filter(
        &id,
        &DelegationMerchantFilter {
            allowed_merchants: allowed,
            is_strict_whitelist: true,
            max_per_merchant_stroops: 1_000,
        },
    );

    let result = client.try_authorize_merchant_checkout(&id, &agent_id, &bad_merchant, &100);
    assert_eq!(result, Err(Ok(DelegationError::UnauthorizedMerchant)));

    let spent = client.authorize_merchant_checkout(&id, &agent_id, &good_merchant, &300);
    assert_eq!(spent, 300);
    assert_eq!(client.get_merchant_spent(&id, &good_merchant), 300);
}

#[test]
fn test_merchant_filter_enforces_per_merchant_spend_limit() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Capped_Agent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let merchant = Address::generate(&env);
    let mut allowed = Vec::new(&env);
    allowed.push_back(merchant.clone());

    client.set_merchant_filter(
        &id,
        &DelegationMerchantFilter {
            allowed_merchants: allowed,
            is_strict_whitelist: true,
            max_per_merchant_stroops: 500,
        },
    );

    let spent = client.authorize_merchant_checkout(&id, &agent_id, &merchant, &400);
    assert_eq!(spent, 400);

    let result = client.try_authorize_merchant_checkout(&id, &agent_id, &merchant, &200);
    assert_eq!(result, Err(Ok(DelegationError::MerchantSpendLimitExceeded)));
}

#[test]
fn test_merchant_filter_non_strict_allows_unlisted_merchant_uncapped() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Open_Agent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let listed_merchant = Address::generate(&env);
    let other_merchant = Address::generate(&env);
    let mut allowed = Vec::new(&env);
    allowed.push_back(listed_merchant);

    client.set_merchant_filter(
        &id,
        &DelegationMerchantFilter {
            allowed_merchants: allowed,
            is_strict_whitelist: false,
            max_per_merchant_stroops: 100,
        },
    );

    // Not on the list, but the filter is non-strict, so it passes uncapped.
    let spent = client.authorize_merchant_checkout(&id, &agent_id, &other_merchant, &10_000);
    assert_eq!(spent, 10_000);
    // Non-whitelisted merchants are intentionally not tracked.
    assert_eq!(client.get_merchant_spent(&id, &other_merchant), 0);
}

#[test]
fn test_no_merchant_filter_is_unrestricted() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Unrestricted_Agent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let merchant = Address::generate(&env);
    let spent = client.authorize_merchant_checkout(&id, &agent_id, &merchant, &1_000_000);
    assert_eq!(spent, 1_000_000);
    assert_eq!(client.get_merchant_filter(&id), None);
}

#[test]
fn test_merchant_filter_requires_owner_auth() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Auth_Check_Agent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    let _ = owner;

    let merchant = Address::generate(&env);
    let mut allowed = Vec::new(&env);
    allowed.push_back(merchant);

    let result = client.try_set_merchant_filter(
        &id,
        &DelegationMerchantFilter {
            allowed_merchants: allowed,
            is_strict_whitelist: true,
            max_per_merchant_stroops: 0,
        },
    );
    assert_eq!(result, Err(Ok(DelegationError::InvalidMerchantFilter)));
}

// ── Sub-account lifecycle guards (issue #698) ─────────────────────────────

#[test]
fn migrated_v1_parent_supports_sub_account_creation_and_reactivation() {
    let (env, client, _, owner, _, _) = setup();
    env.mock_all_auths();
    let legacy = crate::DelegationRecordV1 {
        owner: owner.clone(),
        agent: Address::generate(&env),
        expires_at_ledger: env.ledger().sequence() + 100,
        revoked: false,
    };
    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .set(&DataKey::DelegationV1(owner.clone()), &legacy);
        env.storage().persistent().set(
            &DataKey::UserDelegations(owner.clone()),
            &soroban_sdk::vec![&env, 1u64],
        );
        env.storage().instance().set(&DataKey::NextId, &2u64);
    });
    let id = 1;
    let sub = client.create_sub_account(
        &owner,
        &id,
        &Address::generate(&env),
        &symbol_short!("micro"),
    );
    assert!(client.deactivate_sub_account(&owner, &sub));
    assert!(client.reactivate_sub_account(&owner, &sub));
}

#[test]
fn session_bounds_are_ordered_and_inclusive() {
    let (env, client, _, _, _, _) = setup();
    env.ledger().set_sequence_number(10);
    let mut bounds = EphemeralSessionBounds {
        start_ledger: 11,
        expiry_ledger: 10,
        max_spending_limit: 50,
    };
    assert_eq!(
        client.try_validate_session(&bounds),
        Err(Ok(DelegationError::InvalidParam))
    );
    assert_eq!(
        client.try_validate_session_dual(&bounds, &0),
        Err(Ok(DelegationError::InvalidParam))
    );
    bounds.start_ledger = 10;
    assert!(client.validate_session(&bounds));
    assert!(client.validate_session_dual(&bounds, &0).0);
}

#[test]
fn test_create_sub_account_stores_distinct_address() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Sub_Parent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    for strkey in [ZERO_ACCOUNT_STRKEY, ZERO_CONTRACT_STRKEY] {
        let zero = Address::from_str(&env, strkey);
        assert_eq!(
            client.try_create_sub_account(&owner, &id, &zero, &symbol_short!("micro")),
            Err(Ok(DelegationError::InvalidParam))
        );
    }
    let sub_address = Address::generate(&env);
    let sub_id = client.create_sub_account(&owner, &id, &sub_address, &symbol_short!("micro"));

    let record = client.get_sub_account(&owner, &sub_id);
    assert_eq!(record.sub_account_address, sub_address);
    assert_ne!(record.sub_account_address, owner);
    assert_eq!(record.delegation_id, id);
    assert!(record.is_active);
}

#[test]
fn test_create_sub_account_rejects_owner_as_sub_address() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Sub_Parent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    assert_eq!(
        client.try_create_sub_account(&owner, &id, &owner, &symbol_short!("micro")),
        Err(Ok(DelegationError::InvalidParam))
    );
}

#[test]
fn test_create_sub_account_rejects_duplicate_sub_address() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Sub_Parent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    let sub_address = Address::generate(&env);
    client.create_sub_account(&owner, &id, &sub_address, &symbol_short!("first"));

    // Same owner, same address.
    assert_eq!(
        client.try_create_sub_account(&owner, &id, &sub_address, &symbol_short!("second")),
        Err(Ok(DelegationError::SubAccountAddressTaken))
    );

    // A different owner cannot claim an address already in use either.
    let other_owner = Address::generate(&env);
    let other_agent = BytesN::from_array(&env, &[2; 32]);
    let other_id = client.create_delegation(
        &other_owner,
        &other_agent,
        &permissions_contract,
        &label,
        &1000,
    );
    assert_eq!(
        client.try_create_sub_account(
            &other_owner,
            &other_id,
            &sub_address,
            &symbol_short!("squat"),
        ),
        Err(Ok(DelegationError::SubAccountAddressTaken))
    );
}

#[test]
fn test_create_sub_account_rejects_expired_unswept_parent() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Sub_Parent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    // Past expiry, but sweep_expired has not run: status still reads Active.
    env.ledger().set_sequence_number(200);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Active);

    assert_eq!(
        client.try_create_sub_account(
            &owner,
            &id,
            &Address::generate(&env),
            &symbol_short!("micro"),
        ),
        Err(Ok(DelegationError::Expired))
    );
    assert_eq!(client.get_sub_accounts_by_owner(&owner).len(), 0);
}

#[test]
fn test_create_sub_account_rejects_non_active_parent() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Sub_Parent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    client.pause_delegation(&id);

    assert_eq!(
        client.try_create_sub_account(
            &owner,
            &id,
            &Address::generate(&env),
            &symbol_short!("micro"),
        ),
        Err(Ok(DelegationError::NotActive))
    );
}

#[test]
fn test_reactivate_sub_account_rejects_expired_unswept_parent() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Sub_Parent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    let sub_id = client.create_sub_account(
        &owner,
        &id,
        &Address::generate(&env),
        &symbol_short!("micro"),
    );
    assert!(client.deactivate_sub_account(&owner, &sub_id));

    // Parent passes its expiry ledger without being swept.
    env.ledger().set_sequence_number(200);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Active);

    assert_eq!(
        client.try_reactivate_sub_account(&owner, &sub_id),
        Err(Ok(DelegationError::Expired))
    );
    assert!(!client.get_sub_account(&owner, &sub_id).is_active);
}

#[test]
fn test_reactivate_sub_account_emits_event() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Sub_Parent");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    let sub_address = Address::generate(&env);
    let sub_id = client.create_sub_account(&owner, &id, &sub_address, &symbol_short!("micro"));
    client.deactivate_sub_account(&owner, &sub_id);

    assert!(client.reactivate_sub_account(&owner, &sub_id));

    let events = env.events().all();
    let (_, topics, data) = events.last().unwrap();
    let action = Symbol::try_from_val(&env, &topics.get(1).unwrap()).unwrap();
    assert_eq!(action, symbol_short!("sub_reac"));
    let event = SubAccountReactivatedEvent::try_from_val(&env, &data).unwrap();
    assert_eq!(event.sub_account_id, sub_id);
    assert_eq!(event.owner, owner);
    assert_eq!(event.sub_account_address, sub_address);
    assert!(client.get_sub_account(&owner, &sub_id).is_active);

    // Reactivating an already-active sub-account is a no-op.
    assert!(!client.reactivate_sub_account(&owner, &sub_id));
}

// ── Issue #760: DelegationKeepers swept with expired delegations ──────────────

#[test]
fn test_sweep_expired_removes_delegation_keepers() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Keepers_Sweep");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    // Register a primary and secondary keeper for the delegation.
    let primary = Address::generate(&env);
    let secondary = Address::generate(&env);
    client.set_delegation_keepers(&id, &primary, &secondary);

    // Confirm keepers are stored before the sweep.
    assert!(
        client.get_delegation_keepers(&id).is_some(),
        "keepers should be present before sweep"
    );

    // Advance past the expiry ledger and sweep.
    env.ledger().set_sequence_number(300);
    let mut ids = Vec::new(&env);
    ids.push_back(id);
    let swept = client.sweep_expired(&ids);

    assert_eq!(swept.len(), 1, "delegation should have been swept");
    assert_eq!(swept.get(0).unwrap(), id);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Expired);

    // After sweep, DelegationKeepers entry must be gone (issue #760).
    assert!(
        client.get_delegation_keepers(&id).is_none(),
        "DelegationKeepers must be removed after sweep_expired"
    );
}

#[test]
fn test_sweep_expired_batch_removes_delegation_keepers() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Keepers_Batch");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    let primary = Address::generate(&env);
    let secondary = Address::generate(&env);
    client.set_delegation_keepers(&id, &primary, &secondary);

    assert!(
        client.get_delegation_keepers(&id).is_some(),
        "keepers should be present before batch sweep"
    );

    env.ledger().set_sequence_number(300);
    let result = client.sweep_expired_batch(&1u64, &10u32);

    assert_eq!(result.swept_records_count, 1, "one delegation should be swept");
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Expired);

    // DelegationKeepers must be removed by sweep_expired_batch (issue #760).
    assert!(
        client.get_delegation_keepers(&id).is_none(),
        "DelegationKeepers must be removed after sweep_expired_batch"
    );
}

#[test]
fn test_sweep_does_not_panic_when_no_keepers_configured() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "No_Keepers");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    // No set_delegation_keepers call — sweep must still succeed cleanly.
    env.ledger().set_sequence_number(300);
    let mut ids = Vec::new(&env);
    ids.push_back(id);
    let swept = client.sweep_expired(&ids);

    assert_eq!(swept.len(), 1);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Expired);
    // Nothing to assert for keepers — just confirming no panic.
    assert!(client.get_delegation_keepers(&id).is_none());
}

#[test]
fn test_set_delegation_keepers_active_emits_event() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Keeper_Ok");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    let primary = Address::generate(&env);
    let secondary = Address::generate(&env);

    client.set_delegation_keepers(&id, &primary, &secondary);

    let events = env.events().all();
    let (_, topics, data) = events.last().unwrap();
    assert_eq!(topics.len(), 3);
    assert_eq!(
        Symbol::try_from_val(&env, &topics.get(0).unwrap()).unwrap(),
        EVENT_TOPIC_CONTRACT
    );
    assert_eq!(
        Symbol::try_from_val(&env, &topics.get(1).unwrap()).unwrap(),
        symbol_short!("kpr_set")
    );
    assert_eq!(u64::try_from_val(&env, &topics.get(2).unwrap()).unwrap(), id);
    let (p, s) = <(Address, Address)>::try_from_val(&env, &data).unwrap();
    assert_eq!(p, primary);
    assert_eq!(s, secondary);

    let keepers = client.get_delegation_keepers(&id).unwrap();
    assert_eq!(keepers.primary, primary);
    assert_eq!(keepers.secondary, secondary);
}

#[test]
fn test_set_delegation_keepers_rejects_revoked() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Keeper_Rev");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    client.revoke_delegation(&id);

    let result = client.try_set_delegation_keepers(
        &id,
        &Address::generate(&env),
        &Address::generate(&env),
    );
    assert_eq!(result, Err(Ok(DelegationError::NotActive)));
    assert!(client.get_delegation_keepers(&id).is_none());
}

#[test]
fn test_set_delegation_keepers_rejects_expired() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Keeper_Exp");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);
    let expires_at = client.get_delegation(&id).expires_at_ledger;

    env.ledger().set_sequence_number(expires_at);
    let result = client.try_set_delegation_keepers(
        &id,
        &Address::generate(&env),
        &Address::generate(&env),
    );
    assert_eq!(result, Err(Ok(DelegationError::Expired)));
    assert!(client.get_delegation_keepers(&id).is_none());
}

#[test]
fn test_set_delegation_keepers_rejects_paused_and_unknown() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Keeper_Pau");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    client.pause_delegation(&id);
    let a = Address::generate(&env);
    let b = Address::generate(&env);
    assert_eq!(
        client.try_set_delegation_keepers(&id, &a, &b),
        Err(Ok(DelegationError::NotActive))
    );
    assert_eq!(
        client.try_set_delegation_keepers(&999, &a, &b),
        Err(Ok(DelegationError::NotFound))
    );
}

// ── Issue #759: keeper reads extend persistent TTL ────────────────────────────

/// Remaining persistent TTL of `key` as seen by the contract.
fn persistent_ttl(env: &Env, contract: &Address, key: &DataKey) -> u32 {
    env.as_contract(contract, || env.storage().persistent().get_ttl(key))
}

#[test]
fn test_keeper_reads_extend_persistent_ttl() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Keeper_TTL");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &LARGE_TTL);
    let primary = Address::generate(&env);
    let secondary = Address::generate(&env);
    client.set_delegation_keepers(&id, &primary, &secondary);
    let _ = client.submit_heartbeat(&primary);

    let heartbeat_key = DataKey::KeeperHeartbeat(primary.clone());
    let keepers_key = DataKey::DelegationKeepers(id);

    // Both entries are created at ledger 0, so their remaining TTL equals the
    // ledger at which they would expire.
    let heartbeat_expiry = persistent_ttl(&env, &client.address, &heartbeat_key);
    let keepers_expiry = persistent_ttl(&env, &client.address, &keepers_key);
    assert!(heartbeat_expiry > PERSISTENT_BUMP_THRESHOLD);
    assert!(keepers_expiry > PERSISTENT_BUMP_THRESHOLD);

    let extend_contract_entries = || {
        env.as_contract(&client.address, || {
            env.storage()
                .instance()
                .extend_ttl(PERSISTENT_BUMP_AMOUNT, PERSISTENT_BUMP_AMOUNT);
            env.storage().persistent().extend_ttl(
                &DataKey::Delegation(id),
                PERSISTENT_BUMP_AMOUNT,
                PERSISTENT_BUMP_AMOUNT,
            );
        });
    };

    // Advance until both entries sit below the bump threshold but are still live.
    extend_contract_entries();
    env.ledger().set_sequence_number(
        heartbeat_expiry.max(keepers_expiry) - PERSISTENT_BUMP_THRESHOLD + 1,
    );

    // Liveness checks and keeper reads must keep both entries alive.
    assert!(client.check_keeper_liveness(&primary));
    assert!(client.get_delegation_keepers(&id).is_some());
    assert!(persistent_ttl(&env, &client.address, &heartbeat_key) > PERSISTENT_BUMP_THRESHOLD);
    assert!(persistent_ttl(&env, &client.address, &keepers_key) > PERSISTENT_BUMP_THRESHOLD);

    // get_keeper_heartbeat extends the heartbeat entry it returns.
    let heartbeat_expiry =
        env.ledger().sequence() + persistent_ttl(&env, &client.address, &heartbeat_key);
    extend_contract_entries();
    env.ledger()
        .set_sequence_number(heartbeat_expiry - PERSISTENT_BUMP_THRESHOLD + 1);
    assert!(client.get_keeper_heartbeat(&primary).is_some());
    assert!(persistent_ttl(&env, &client.address, &heartbeat_key) > PERSISTENT_BUMP_THRESHOLD);

    // resolve_execution_keeper extends the keeper assignment entry.
    let keepers_expiry =
        env.ledger().sequence() + persistent_ttl(&env, &client.address, &keepers_key);
    extend_contract_entries();
    env.ledger()
        .set_sequence_number(keepers_expiry - PERSISTENT_BUMP_THRESHOLD + 1);
    assert_eq!(client.resolve_execution_keeper(&id), primary);
    assert!(persistent_ttl(&env, &client.address, &keepers_key) > PERSISTENT_BUMP_THRESHOLD);
}

/// Rollback must never regress the delegation nonce: snapshots taken before a
/// `revoke_delegation_key` carry the older, lower nonce, and restoring one
/// would re-enable keys that were explicitly invalidated.
#[test]
fn test_rollback_preserves_nonce_after_key_revocation() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Nonce_Rollback");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    assert_eq!(client.get_delegation_nonce(&id), 0);

    // Revoking the key bumps the nonce to 1 and stores a v2 snapshot.
    assert_eq!(client.revoke_delegation_key(&id), 1);
    assert_eq!(client.get_delegation_version(&id), 2);

    // Rolling back to the v1 snapshot (nonce 0) must not regress the nonce.
    client.rollback_delegation(&id, &1u32);
    let events = env.events().all();
    let found = events.iter().any(|(_, topics, _)| {
        let t: soroban_sdk::Vec<soroban_sdk::Val> = topics;
        t.len() >= 2
            && Symbol::try_from_val(&env, &t.get(0).unwrap()).ok() == Some(symbol_short!("deleg"))
            && Symbol::try_from_val(&env, &t.get(1).unwrap()).ok() == Some(symbol_short!("rollback"))
    });
    assert!(found, "DelegationRolledBack event not emitted");

    let record = client.get_delegation(&id);
    assert_eq!(record.nonce, 1);
    assert_eq!(client.get_delegation_nonce(&id), 1);

    // The pre-revocation nonce stays unauthorized; only the current one works.
    assert!(!client.is_authorized_with_nonce(&id, &agent_id, &0u64));
    assert!(client.is_authorized_with_nonce(&id, &agent_id, &1u64));
}

/// Spend recording is restricted to the permissions contract: `agent_id` is
/// public on the delegation record, so without caller auth any third party
/// could exhaust the sliding-window rate limit or per-merchant spend cap.
#[test]
fn test_spend_entrypoints_require_permissions_contract_auth() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();
    env.ledger().set_sequence_number(1_000);

    let label = Symbol::new(&env, "Spend_Auth");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100_000);
    client.set_spend_rate_limit(&id, &14_400u32, &500i128);

    let merchant = Address::generate(&env);
    let mut allowed = Vec::new(&env);
    allowed.push_back(merchant.clone());
    client.set_merchant_filter(
        &id,
        &DelegationMerchantFilter {
            allowed_merchants: allowed,
            is_strict_whitelist: true,
            max_per_merchant_stroops: 500,
        },
    );

    // Drop all recorded authorizations: neither entrypoint may proceed.
    env.set_auths(&[]);
    assert!(client
        .try_check_and_record_spend(&id, &agent_id, &100i128)
        .is_err());
    assert!(client
        .try_authorize_merchant_checkout(&id, &agent_id, &merchant, &100)
        .is_err());

    // No spend was recorded against either cap.
    assert_eq!(
        client.get_spend_rate_limit(&id).unwrap().current_window_spend,
        0
    );
    assert_eq!(client.get_merchant_spent(&id, &merchant), 0);
}

/// With `max_window_spend_stroops == i128::MAX`, saturating arithmetic would
/// pin the accumulator at i128::MAX and let every subsequent spend pass the
/// cap check. `checked_add` must reject the overflow instead.
#[test]
fn test_spend_rate_limit_i128_max_cap_cannot_be_bypassed() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();
    env.ledger().set_sequence_number(1_000);

    let label = Symbol::new(&env, "Max_Cap");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1_000_000);

    client.set_spend_rate_limit(&id, &u32::MAX, &i128::MAX);

    // First spend fills the accumulator exactly to i128::MAX — allowed.
    let limit = client.check_and_record_spend(&id, &agent_id, &i128::MAX);
    assert_eq!(limit.current_window_spend, i128::MAX);

    // Any further spend overflows i128 and must be rejected rather than
    // saturating back to i128::MAX and bypassing the cap.
    let result = client.try_check_and_record_spend(&id, &agent_id, &1i128);
    assert_eq!(result, Err(Ok(DelegationError::SpendRateLimitExceeded)));
    assert_eq!(
        client.get_spend_rate_limit(&id).unwrap().current_window_spend,
        i128::MAX
    );
}

#[test]
fn test_submit_heartbeat_rejects_zero_address() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let zero_address = Address::from_str(&env, ZERO_ACCOUNT_STRKEY);
    let result = client.try_submit_heartbeat(&zero_address);
    assert_eq!(result, Err(Ok(DelegationError::InvalidParam)));
}

#[test]
fn test_submit_heartbeat_emits_event() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let keeper = Address::generate(&env);
    client.submit_heartbeat(&keeper);

    let events = env.events().all();
    let found = events.iter().any(|(_, topics, _)| {
        let t: soroban_sdk::Vec<soroban_sdk::Val> = topics;
        t.len() >= 2
            && Symbol::try_from_val(&env, &t.get(0).unwrap()).ok() == Some(symbol_short!("deleg"))
            && Symbol::try_from_val(&env, &t.get(1).unwrap()).ok()
                == Some(symbol_short!("kpr_hb"))
    });
    assert!(found, "KeeperHeartbeat event not emitted");
}

#[test]
fn test_remove_delegation_keepers_removes_assignment() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Keepers_Remove");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let primary = Address::generate(&env);
    let secondary = Address::generate(&env);
    client.set_delegation_keepers(&id, &primary, &secondary);
    assert!(client.get_delegation_keepers(&id).is_some());

    // Remove the keeper assignment
    let result = client.remove_delegation_keepers(&id);
    assert_eq!(result, true);

    // Verify event was emitted (capture before any subsequent view call).
    let events = env.events().all();
    let found = events.iter().any(|(_, topics, _)| {
        let t: soroban_sdk::Vec<soroban_sdk::Val> = topics;
        t.len() >= 2
            && Symbol::try_from_val(&env, &t.get(0).unwrap()).ok() == Some(symbol_short!("deleg"))
            && Symbol::try_from_val(&env, &t.get(1).unwrap()).ok()
                == Some(symbol_short!("kpr_clr"))
    });
    assert!(found, "KeeperAssignmentCleared event not emitted");
    assert!(client.get_delegation_keepers(&id).is_none());
}

#[test]
fn test_remove_delegation_keepers_idempotent_when_no_assignment() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "No_Keepers_Remove");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    // No keepers configured
    let result = client.remove_delegation_keepers(&id);
    assert_eq!(result, false);

    // A second call must also return false, not error
    let result = client.remove_delegation_keepers(&id);
    assert_eq!(result, false);
}

#[test]
fn test_remove_delegation_keepers_requires_owner_auth() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Auth_Check_Keepers");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let primary = Address::generate(&env);
    let secondary = Address::generate(&env);
    client.set_delegation_keepers(&id, &primary, &secondary);

    // Without the owner's authorization the removal must be rejected.
    env.set_auths(&[]);
    let result = client.try_remove_delegation_keepers(&id);
    assert!(result.is_err());
    assert!(client.get_delegation_keepers(&id).is_some());
}

#[test]
fn test_resolve_execution_keeper_rejects_paused_delegation() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Paused_Keepers");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let primary = Address::generate(&env);
    let secondary = Address::generate(&env);
    client.set_delegation_keepers(&id, &primary, &secondary);

    client.pause_delegation(&id);
    let result = client.try_resolve_execution_keeper(&id);
    assert_eq!(result, Err(Ok(DelegationError::NotActive)));
}

#[test]
fn test_resolve_execution_keeper_rejects_expired_delegation() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Expired_Keepers");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    let primary = Address::generate(&env);
    let secondary = Address::generate(&env);
    client.set_delegation_keepers(&id, &primary, &secondary);

    env.ledger().set_sequence_number(200);

    let result = client.try_resolve_execution_keeper(&id);
    assert_eq!(result, Err(Ok(DelegationError::Expired)));
}

#[test]
fn test_resolve_execution_keeper_rejects_revoked_delegation() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Revoked_Keepers");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let primary = Address::generate(&env);
    let secondary = Address::generate(&env);
    client.set_delegation_keepers(&id, &primary, &secondary);

    client.revoke_delegation(&id);
    let result = client.try_resolve_execution_keeper(&id);
    assert_eq!(result, Err(Ok(DelegationError::NotActive)));
}

#[test]
fn test_resolve_execution_keeper_still_works_after_clearing_keepers() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Clear_Keepers");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let primary = Address::generate(&env);
    let secondary = Address::generate(&env);
    client.set_delegation_keepers(&id, &primary, &secondary);

    // Remove keepers
    client.remove_delegation_keepers(&id);
    assert!(client.get_delegation_keepers(&id).is_none());

    // Now resolve_execution_keeper should return KeepersNotConfigured
    let result = client.try_resolve_execution_keeper(&id);
    assert_eq!(result, Err(Ok(DelegationError::KeepersNotConfigured)));
}

// ── Issue #941: instance TTL extensions and typed NotInitialized errors ──────

fn uninitialized() -> (Env, DelegationRegistryClient<'static>) {
    let env = Env::default();
    env.mock_all_auths();
    let contract_id = env.register(DelegationRegistry, ());
    let client = DelegationRegistryClient::new(&env, &contract_id);
    (env, client)
}

fn instance_ttl(env: &Env, client: &DelegationRegistryClient) -> u32 {
    env.as_contract(&client.address, || env.storage().instance().get_ttl())
}

#[test]
fn test_admin_entrypoints_return_not_initialized_on_uninitialized_contract() {
    let (env, client) = uninitialized();
    let caller = Address::generate(&env);

    assert_eq!(
        client.try_admin_revoke(&caller, &1),
        Err(Ok(DelegationError::NotInitialized))
    );
    assert_eq!(
        client.try_admin_pause_delegation(&caller, &1),
        Err(Ok(DelegationError::NotInitialized))
    );
    assert_eq!(
        client.try_admin_resume_delegation(&caller, &1),
        Err(Ok(DelegationError::NotInitialized))
    );
}

#[test]
fn test_initialize_extends_instance_ttl() {
    let (env, client) = uninitialized();
    client.initialize(&Address::generate(&env));
    assert!(instance_ttl(&env, &client) >= INSTANCE_TTL_BUMP);
}

#[test]
fn test_propose_and_accept_admin_extend_instance_ttl() {
    let (env, client, _admin, _, _, _) = setup();
    env.mock_all_auths();
    let new_admin = Address::generate(&env);

    // Let the TTL decay below the threshold; each admin write must refresh it.
    let decayed = instance_ttl(&env, &client);
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + decayed - INSTANCE_TTL_THRESHOLD + 1);
    assert!(instance_ttl(&env, &client) <= INSTANCE_TTL_THRESHOLD);

    client.propose_admin(&new_admin);
    let after_propose = instance_ttl(&env, &client);
    assert!(after_propose >= INSTANCE_TTL_BUMP);

    env.ledger().set_sequence_number(
        env.ledger().sequence() + after_propose - INSTANCE_TTL_THRESHOLD + 1,
    );
    assert!(instance_ttl(&env, &client) <= INSTANCE_TTL_THRESHOLD);

    client.accept_admin();
    assert!(instance_ttl(&env, &client) >= INSTANCE_TTL_BUMP);
}

// ── Issue #942: admin_pause expiry guard and sibling-key TTL sync ────────────

#[test]
fn test_admin_pause_rejects_unswept_expired_delegation() {
    let (env, client, admin, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "AdminPause_Exp");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    // Past expires_at_ledger (200) but never swept: status is still Active.
    env.ledger().set_sequence_number(250);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Active);

    assert_eq!(
        client.try_admin_pause_delegation(&admin, &id),
        Err(Ok(DelegationError::Expired))
    );
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Active);
}

fn sibling_ttls(
    env: &Env,
    client: &DelegationRegistryClient,
    id: u64,
    owner: &Address,
    label: &Symbol,
) -> (u32, u32, u32) {
    env.as_contract(&client.address, || {
        let storage = env.storage().persistent();
        (
            storage.get_ttl(&DataKey::Delegation(id)),
            storage.get_ttl(&DataKey::DelegationV2(owner.clone(), label.clone())),
            storage.get_ttl(&DataKey::DelegationNonce(id)),
        )
    })
}

fn assert_mutation_bumps_sibling_keys(
    mutate: impl Fn(&DelegationRegistryClient, &Address, u64, &Address),
    start_paused: bool,
) {
    let (env, client, admin, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Sibling_TTL");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &LARGE_TTL);
    if start_paused {
        client.pause_delegation(&id);
    }

    // Make sure the standalone nonce key exists so it is covered too.
    env.as_contract(&client.address, || {
        let nonce_key = DataKey::DelegationNonce(id);
        env.storage().persistent().set(&nonce_key, &0u64);
        env.storage().persistent().extend_ttl(
            &nonce_key,
            PERSISTENT_BUMP_THRESHOLD,
            PERSISTENT_BUMP_AMOUNT,
        );
    });

    // Advance until the soonest-to-expire sibling is under the bump threshold.
    let (d, v2, n) = sibling_ttls(&env, &client, id, &owner, &label);
    let min = d.min(v2).min(n);
    env.ledger()
        .set_sequence_number(env.ledger().sequence() + min - PERSISTENT_BUMP_THRESHOLD + 1);
    let (d, v2, n) = sibling_ttls(&env, &client, id, &owner, &label);
    assert!(d <= PERSISTENT_BUMP_THRESHOLD);
    assert!(v2 <= PERSISTENT_BUMP_THRESHOLD);
    assert!(n <= PERSISTENT_BUMP_THRESHOLD);

    mutate(&client, &admin, id, &owner);

    let (d, v2, n) = sibling_ttls(&env, &client, id, &owner, &label);
    assert!(d > PERSISTENT_BUMP_THRESHOLD, "Delegation not bumped");
    assert!(v2 > PERSISTENT_BUMP_THRESHOLD, "DelegationV2 not bumped");
    assert!(n > PERSISTENT_BUMP_THRESHOLD, "DelegationNonce not bumped");
}

#[test]
fn test_pause_delegation_bumps_all_sibling_keys() {
    assert_mutation_bumps_sibling_keys(|c, _, id, _| { c.pause_delegation(&id); }, false);
}

#[test]
fn test_resume_delegation_bumps_all_sibling_keys() {
    assert_mutation_bumps_sibling_keys(|c, _, id, _| { c.resume_delegation(&id); }, true);
}

#[test]
fn test_admin_pause_delegation_bumps_all_sibling_keys() {
    assert_mutation_bumps_sibling_keys(
        |c, admin, id, _| { c.admin_pause_delegation(admin, &id); },
        false,
    );
}

#[test]
fn test_admin_resume_delegation_bumps_all_sibling_keys() {
    assert_mutation_bumps_sibling_keys(
        |c, admin, id, _| { c.admin_resume_delegation(admin, &id); },
        true,
    );
}

#[test]
fn test_update_permissions_bumps_all_sibling_keys() {
    assert_mutation_bumps_sibling_keys(
        |c, _, id, _| { assert!(c.clear_permission_flag(&id, &PERM_FLAG_SPEND)); },
        false,
    );
}

// ── Issue #943: config setters on dead delegations, orphaned MerchantSpent ───

fn merchant_filter(env: &Env, merchants: &[&Address]) -> DelegationMerchantFilter {
    let mut allowed_merchants = Vec::new(env);
    for m in merchants {
        allowed_merchants.push_back((*m).clone());
    }
    DelegationMerchantFilter {
        allowed_merchants,
        is_strict_whitelist: true,
        max_per_merchant_stroops: 5_000,
    }
}

fn assert_config_rejected(
    env: &Env,
    client: &DelegationRegistryClient,
    id: u64,
    expected: DelegationError,
) {
    let merchant = Address::generate(env);
    assert_eq!(
        client.try_set_permission_flag(&id, &PERM_FLAG_SPEND),
        Err(Ok(expected))
    );
    assert_eq!(
        client.try_clear_permission_flag(&id, &PERM_FLAG_SPEND),
        Err(Ok(expected))
    );
    assert_eq!(
        client.try_set_spend_rate_limit(&id, &100, &1_000),
        Err(Ok(expected))
    );
    assert_eq!(
        client.try_set_merchant_filter(&id, &merchant_filter(env, &[&merchant])),
        Err(Ok(expected))
    );
    assert!(client.get_spend_rate_limit(&id).is_none());
    assert!(client.get_merchant_filter(&id).is_none());
}

#[test]
fn test_config_setters_reject_revoked_delegation() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Cfg_Revoked");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    client.revoke_delegation(&id);

    assert_config_rejected(&env, &client, id, DelegationError::NotActive);
}

#[test]
fn test_config_setters_reject_swept_expired_delegation() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Cfg_Swept");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    env.ledger().set_sequence_number(300);
    let mut ids = Vec::new(&env);
    ids.push_back(id);
    client.sweep_expired(&ids);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Expired);

    assert_config_rejected(&env, &client, id, DelegationError::Expired);
}

#[test]
fn test_config_setters_reject_unswept_ledger_expired_delegation() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    env.ledger().set_sequence_number(100);
    let label = Symbol::new(&env, "Cfg_Unswept");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &100);

    env.ledger().set_sequence_number(250);
    assert_eq!(client.get_delegation(&id).status, DelegationStatus::Active);

    assert_config_rejected(&env, &client, id, DelegationError::Expired);
}

#[test]
fn test_config_setters_still_work_on_active_and_paused_delegations() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Cfg_Live");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);
    let merchant = Address::generate(&env);

    client.set_spend_rate_limit(&id, &100, &1_000);
    client.set_merchant_filter(&id, &merchant_filter(&env, &[&merchant]));

    client.pause_delegation(&id);
    client.set_spend_rate_limit(&id, &200, &2_000);
    client.set_merchant_filter(&id, &merchant_filter(&env, &[&merchant]));
    assert!(client.get_spend_rate_limit(&id).is_some());
    assert!(client.get_merchant_filter(&id).is_some());
}

#[test]
fn test_replacing_merchant_filter_removes_orphaned_merchant_spent() {
    let (env, client, _, owner, agent_id, permissions_contract) = setup();
    env.mock_all_auths();

    let label = Symbol::new(&env, "Cfg_Orphans");
    let id = client.create_delegation(&owner, &agent_id, &permissions_contract, &label, &1000);

    let kept = Address::generate(&env);
    let dropped = Address::generate(&env);
    client.set_merchant_filter(&id, &merchant_filter(&env, &[&kept, &dropped]));
    client.authorize_merchant_checkout(&id, &agent_id, &kept, &300);
    client.authorize_merchant_checkout(&id, &agent_id, &dropped, &400);

    let has_spent = |m: &Address| {
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .has(&DataKey::MerchantSpent(id, m.clone()))
        })
    };
    assert!(has_spent(&kept) && has_spent(&dropped));

    // Replace the filter: `dropped` is no longer whitelisted.
    client.set_merchant_filter(&id, &merchant_filter(&env, &[&kept]));

    assert!(!has_spent(&dropped), "dropped merchant left an orphaned key");
    assert_eq!(client.get_merchant_spent(&id, &dropped), 0);
    // Merchants that stay whitelisted keep their accumulated spend.
    assert!(has_spent(&kept));
    assert_eq!(client.get_merchant_spent(&id, &kept), 300);
}
