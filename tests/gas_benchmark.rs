#![cfg(test)]

use delego_escrow::{AdminAction, EscrowConfig, EscrowContract, EscrowContractClient, Milestone};
use soroban_sdk::{
    testutils::{Address as _, Ledger as _},
    token, Address, BytesN, Env, Symbol, Vec,
};

fn milestone(env: &Env, id: u32, amount: i128, label: &str) -> Milestone {
    Milestone {
        milestone_id: id,
        amount,
        description: Symbol::new(env, label),
        is_completed: false,
        completed_at: 0,
    }
}

#[test]
fn gas_benchmark() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let buyer = Address::generate(&env);
    let seller = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let sac = token::StellarAssetClient::new(&env, &token);
    sac.mint(&buyer, &10_000i128);

    let config = EscrowConfig {
        admin: admin.clone(),
        fee_bps: 0,
        treasury: admin.clone(),
        min_amount: 1,
        max_amount: 1_000_000,
        min_fee_floor_stroops: 0,
        max_fee_ceiling_stroops: 0,
    };
    let escrow_id = env.register(EscrowContract, (config,));
    let client = EscrowContractClient::new(&env, &escrow_id);
    client.set_security_guardian(&admin, &Address::generate(&env));
    let action = AdminAction::AddToken(token.clone());
    let queued = client.queue_admin_action(&admin, &action);
    let proposal = client.get_admin_action(&queued).unwrap();
    env.ledger().with_mut(|l| {
        l.sequence_number = proposal.pending.unlock_ledger;
        l.timestamp = proposal.unlock_timestamp;
    });
    client.add_token(&admin, &token);

    let milestones = Vec::from_array(
        &env,
        [
            milestone(&env, 1, 300, "m1"),
            milestone(&env, 2, 400, "m2"),
            milestone(&env, 3, 300, "m3"),
        ],
    );

    env.cost_estimate().budget().reset_default();
    let _id = client.create_milestone_escrow(
        &buyer,
        &seller,
        &token,
        &BytesN::from_array(&env, &[7; 32]),
        &1000u32,
        &milestones,
    );
    let budget = env.cost_estimate().budget();
    let create_cpu = budget.cpu_instruction_cost();
    let create_mem = budget.memory_bytes_cost();

    let create_le_cpu: u64 = 15_000_000;
    let create_le_mem: u64 = 3_000_000;
    assert!(create_cpu <= create_le_cpu + (create_le_cpu / 10));
    assert!(create_mem <= create_le_mem + (create_le_mem / 10));
}

#[test]
fn gas_benchmark_complete_milestone() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let buyer = Address::generate(&env);
    let seller = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let sac = token::StellarAssetClient::new(&env, &token);
    sac.mint(&buyer, &10_000i128);

    let config = EscrowConfig {
        admin: admin.clone(),
        fee_bps: 0,
        treasury: admin.clone(),
        min_amount: 1,
        max_amount: 1_000_000,
        min_fee_floor_stroops: 0,
        max_fee_ceiling_stroops: 0,
    };
    let escrow_id = env.register(EscrowContract, (config,));
    let client = EscrowContractClient::new(&env, &escrow_id);
    client.set_security_guardian(&admin, &Address::generate(&env));
    let action = AdminAction::AddToken(token.clone());
    let queued = client.queue_admin_action(&admin, &action);
    let proposal = client.get_admin_action(&queued).unwrap();
    env.ledger().with_mut(|l| {
        l.sequence_number = proposal.pending.unlock_ledger;
        l.timestamp = proposal.unlock_timestamp;
    });
    client.add_token(&admin, &token);

    let milestones = Vec::from_array(
        &env,
        [
            milestone(&env, 1, 300, "m1"),
            milestone(&env, 2, 400, "m2"),
            milestone(&env, 3, 300, "m3"),
        ],
    );

    let id = client.create_milestone_escrow(
        &buyer,
        &seller,
        &token,
        &BytesN::from_array(&env, &[7; 32]),
        &1000u32,
        &milestones,
    );

    env.cost_estimate().budget().reset_default();
    client.complete_milestone(&buyer, &id, &1);
    let budget = env.cost_estimate().budget();
    let complete_cpu = budget.cpu_instruction_cost();
    let complete_mem = budget.memory_bytes_cost();

    let complete_le_cpu: u64 = 10_000_000;
    let complete_le_mem: u64 = 2_000_000;
    assert!(complete_cpu <= complete_le_cpu + (complete_le_cpu / 10));
    assert!(complete_mem <= complete_le_mem + (complete_le_mem / 10));
}

#[test]
fn gas_benchmark_withdraw_funds() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let buyer = Address::generate(&env);
    let seller = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let sac = token::StellarAssetClient::new(&env, &token);
    sac.mint(&buyer, &10_000i128);

    let config = EscrowConfig {
        admin: admin.clone(),
        fee_bps: 0,
        treasury: admin.clone(),
        min_amount: 1,
        max_amount: 1_000_000,
        min_fee_floor_stroops: 0,
        max_fee_ceiling_stroops: 0,
    };
    let escrow_id = env.register(EscrowContract, (config,));
    let client = EscrowContractClient::new(&env, &escrow_id);
    client.set_security_guardian(&admin, &Address::generate(&env));
    let action = AdminAction::AddToken(token.clone());
    let queued = client.queue_admin_action(&admin, &action);
    let proposal = client.get_admin_action(&queued).unwrap();
    env.ledger().with_mut(|l| {
        l.sequence_number = proposal.pending.unlock_ledger;
        l.timestamp = proposal.unlock_timestamp;
    });
    client.add_token(&admin, &token);

    let milestones = Vec::from_array(
        &env,
        [
            milestone(&env, 1, 300, "m1"),
            milestone(&env, 2, 400, "m2"),
            milestone(&env, 3, 300, "m3"),
        ],
    );

    let id = client.create_milestone_escrow(
        &buyer,
        &seller,
        &token,
        &BytesN::from_array(&env, &[7; 32]),
        &1000u32,
        &milestones,
    );
    client.complete_milestone(&buyer, &id, &1);

    env.cost_estimate().budget().reset_default();
    client.withdraw(&seller, &id);
    let budget = env.cost_estimate().budget();
    let withdraw_cpu = budget.cpu_instruction_cost();
    let withdraw_mem = budget.memory_bytes_cost();

    let withdraw_le_cpu: u64 = 8_000_000;
    let withdraw_le_mem: u64 = 1_500_000;
    assert!(withdraw_cpu <= withdraw_le_cpu + (withdraw_le_cpu / 10));
    assert!(withdraw_mem <= withdraw_le_mem + (withdraw_le_mem / 10));
}

#[test]
fn gas_benchmark_cancel_escrow() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let buyer = Address::generate(&env);
    let seller = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let sac = token::StellarAssetClient::new(&env, &token);
    sac.mint(&buyer, &10_000i128);

    let config = EscrowConfig {
        admin: admin.clone(),
        fee_bps: 0,
        treasury: admin.clone(),
        min_amount: 1,
        max_amount: 1_000_000,
        min_fee_floor_stroops: 0,
        max_fee_ceiling_stroops: 0,
    };
    let escrow_id = env.register(EscrowContract, (config,));
    let client = EscrowContractClient::new(&env, &escrow_id);
    client.set_security_guardian(&admin, &Address::generate(&env));
    let action = AdminAction::AddToken(token.clone());
    let queued = client.queue_admin_action(&admin, &action);
    let proposal = client.get_admin_action(&queued).unwrap();
    env.ledger().with_mut(|l| {
        l.sequence_number = proposal.pending.unlock_ledger;
        l.timestamp = proposal.unlock_timestamp;
    });
    client.add_token(&admin, &token);

    let milestones = Vec::from_array(
        &env,
        [
            milestone(&env, 1, 300, "m1"),
            milestone(&env, 2, 400, "m2"),
            milestone(&env, 3, 300, "m3"),
        ],
    );

    let id = client.create_milestone_escrow(
        &buyer,
        &seller,
        &token,
        &BytesN::from_array(&env, &[7; 32]),
        &1000u32,
        &milestones,
    );

    env.cost_estimate().budget().reset_default();
    client.cancel_escrow(&buyer, &id);
    let budget = env.cost_estimate().budget();
    let cancel_cpu = budget.cpu_instruction_cost();
    let cancel_mem = budget.memory_bytes_cost();

    let cancel_le_cpu: u64 = 9_000_000;
    let cancel_le_mem: u64 = 1_800_000;
    assert!(cancel_cpu <= cancel_le_cpu + (cancel_le_cpu / 10));
    assert!(cancel_mem <= cancel_le_mem + (cancel_le_mem / 10));
}

#[test]
fn gas_benchmark_dispute_escrow() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let buyer = Address::generate(&env);
    let seller = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let sac = token::StellarAssetClient::new(&env, &token);
    sac.mint(&buyer, &10_000i128);

    let config = EscrowConfig {
        admin: admin.clone(),
        fee_bps: 0,
        treasury: admin.clone(),
        min_amount: 1,
        max_amount: 1_000_000,
        min_fee_floor_stroops: 0,
        max_fee_ceiling_stroops: 0,
    };
    let escrow_id = env.register(EscrowContract, (config,));
    let client = EscrowContractClient::new(&env, &escrow_id);
    client.set_security_guardian(&admin, &Address::generate(&env));
    let action = AdminAction::AddToken(token.clone());
    let queued = client.queue_admin_action(&admin, &action);
    let proposal = client.get_admin_action(&queued).unwrap();
    env.ledger().with_mut(|l| {
        l.sequence_number = proposal.pending.unlock_ledger;
        l.timestamp = proposal.unlock_timestamp;
    });
    client.add_token(&admin, &token);

    let milestones = Vec::from_array(
        &env,
        [
            milestone(&env, 1, 300, "m1"),
            milestone(&env, 2, 400, "m2"),
            milestone(&env, 3, 300, "m3"),
        ],
    );

    let id = client.create_milestone_escrow(
        &buyer,
        &seller,
        &token,
        &BytesN::from_array(&env, &[7; 32]),
        &1000u32,
        &milestones,
    );

    env.cost_estimate().budget().reset_default();
    client.dispute(&buyer, &id);
    let budget = env.cost_estimate().budget();
    let dispute_cpu = budget.cpu_instruction_cost();
    let dispute_mem = budget.memory_bytes_cost();

    let dispute_le_cpu: u64 = 7_000_000;
    let dispute_le_mem: u64 = 1_200_000;
    assert!(dispute_cpu <= dispute_le_cpu + (dispute_le_cpu / 10));
    assert!(dispute_mem <= dispute_le_mem + (dispute_le_mem / 10));
}

#[test]
fn gas_benchmark_get_escrow() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let buyer = Address::generate(&env);
    let seller = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let sac = token::StellarAssetClient::new(&env, &token);
    sac.mint(&buyer, &10_000i128);

    let config = EscrowConfig {
        admin: admin.clone(),
        fee_bps: 0,
        treasury: admin.clone(),
        min_amount: 1,
        max_amount: 1_000_000,
        min_fee_floor_stroops: 0,
        max_fee_ceiling_stroops: 0,
    };
    let escrow_id = env.register(EscrowContract, (config,));
    let client = EscrowContractClient::new(&env, &escrow_id);
    client.set_security_guardian(&admin, &Address::generate(&env));
    let action = AdminAction::AddToken(token.clone());
    let queued = client.queue_admin_action(&admin, &action);
    let proposal = client.get_admin_action(&queued).unwrap();
    env.ledger().with_mut(|l| {
        l.sequence_number = proposal.pending.unlock_ledger;
        l.timestamp = proposal.unlock_timestamp;
    });
    client.add_token(&admin, &token);

    let milestones = Vec::from_array(
        &env,
        [
            milestone(&env, 1, 300, "m1"),
            milestone(&env, 2, 400, "m2"),
            milestone(&env, 3, 300, "m3"),
        ],
    );

    let id = client.create_milestone_escrow(
        &buyer,
        &seller,
        &token,
        &BytesN::from_array(&env, &[7; 32]),
        &1000u32,
        &milestones,
    );

    env.cost_estimate().budget().reset_default();
    let _escrow = client.get_escrow(&id);
    let budget = env.cost_estimate().budget();
    let get_cpu = budget.cpu_instruction_cost();
    let get_mem = budget.memory_bytes_cost();

    let get_le_cpu: u64 = 5_000_000;
    let get_le_mem: u64 = 1_000_000;
    assert!(get_cpu <= get_le_cpu + (get_le_cpu / 10));
    assert!(get_mem <= get_le_mem + (get_le_mem / 10));
}
