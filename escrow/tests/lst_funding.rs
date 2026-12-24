//! Regression tests for LST funding of a `Created` escrow (issue #764).

use delego_escrow::{
    lst_support::LST_RATE_SCALE, EscrowConfig, EscrowContract, EscrowContractClient,
    EscrowError, EscrowStatus, SplitSettlementRequest, ESCROW_FLAG_FUNDED,
};
use soroban_sdk::{
    contract, contractimpl, contracttype,
    testutils::{Address as _, Ledger},
    token::StellarAssetClient,
    Address, BytesN, Env,
};

#[contracttype]
#[derive(Clone)]
enum LstKey {
    Balance(Address),
    Rate,
}

/// Minimal SEP-41 + `exchange_rate` mock so the escrow can lock LST shares.
#[contract]
struct MockLst;

#[contractimpl]
impl MockLst {
    pub fn set_rate(env: Env, rate: i128) {
        env.storage().instance().set(&LstKey::Rate, &rate);
    }

    pub fn exchange_rate(env: Env) -> i128 {
        env.storage()
            .instance()
            .get(&LstKey::Rate)
            .unwrap_or(LST_RATE_SCALE)
    }

    pub fn mint(env: Env, to: Address, amount: i128) {
        let key = LstKey::Balance(to);
        let balance: i128 = env.storage().persistent().get(&key).unwrap_or(0);
        env.storage().persistent().set(&key, &(balance + amount));
    }

    pub fn balance(env: Env, who: Address) -> i128 {
        env.storage()
            .persistent()
            .get(&LstKey::Balance(who))
            .unwrap_or(0)
    }

    pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
        let from_key = LstKey::Balance(from);
        let to_key = LstKey::Balance(to);
        let from_balance: i128 = env.storage().persistent().get(&from_key).unwrap_or(0);
        let to_balance: i128 = env.storage().persistent().get(&to_key).unwrap_or(0);
        env.storage()
            .persistent()
            .set(&from_key, &(from_balance - amount));
        env.storage()
            .persistent()
            .set(&to_key, &(to_balance + amount));
    }
}

struct Fixture<'a> {
    env: Env,
    client: EscrowContractClient<'a>,
    buyer: Address,
    seller: Address,
    token: Address,
    lst: Address,
    contract: Address,
}

fn setup<'a>() -> Fixture<'a> {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let treasury = Address::generate(&env);
    let config = EscrowConfig {
        admin: admin.clone(),
        fee_bps: 0,
        treasury,
        min_amount: 1,
        max_amount: 1_000_000,
        min_fee_floor_stroops: 0,
        max_fee_ceiling_stroops: 0,
    };
    let contract = env.register(EscrowContract, (config,));
    let client = EscrowContractClient::new(&env, &contract);

    let buyer = Address::generate(&env);
    let seller = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let lst = env.register(MockLst, ());

    assert!(client.add_token(&admin, &token));
    client.set_lst_whitelisted(&admin, &lst, &true);
    MockLstClient::new(&env, &lst).mint(&buyer, &1_000);

    // The test isolates the escrow state machine: `fund_with_lst` locks LST
    // shares, so the payout asset already in escrow custody is seeded here to
    // let `release` complete.
    StellarAssetClient::new(&env, &token).mint(&contract, &1_000);

    Fixture {
        env,
        client,
        buyer,
        seller,
        token,
        lst,
        contract,
    }
}

#[test]
fn funding_created_escrow_with_lst_marks_it_funded_and_settles() {
    let f = setup();
    let id = f.client.create(
        &f.buyer,
        &f.seller,
        &f.token,
        &1_000,
        &BytesN::from_array(&f.env, &[1; 32]),
        &10_000,
        &None::<BytesN<32>>,
        &None::<soroban_sdk::Symbol>,
    );

    let created = f.client.get_escrow(&id);
    assert_eq!(created.status, EscrowStatus::Created);
    assert!(!created.flags.has_flag(ESCROW_FLAG_FUNDED));

    f.env.ledger().with_mut(|ledger| ledger.timestamp += 5);
    let collateral = f.client.fund_with_lst(&id, &f.buyer, &f.lst, &1_000);
    assert_eq!(collateral.initial_share_balance, 1_000);
    assert_eq!(collateral.exchange_rate_snapshot, LST_RATE_SCALE);

    let funded = f.client.get_escrow(&id);
    assert_eq!(funded.status, EscrowStatus::Funded);
    assert!(funded.flags.has_flag(ESCROW_FLAG_FUNDED));
    assert_eq!(funded.updated_at, f.env.ledger().timestamp());
    let recorded = f.client.get_lst_collateral(&id).unwrap();
    assert_eq!(recorded.order_id, id);
    assert_eq!(recorded.lst_token_address, f.lst);
    assert_eq!(
        recorded.initial_share_balance,
        collateral.initial_share_balance
    );
    assert_eq!(
        recorded.exchange_rate_snapshot,
        collateral.exchange_rate_snapshot
    );

    // LST collateral can only be locked once, and the escrow can no longer be
    // funded through the standard path.
    assert!(matches!(
        f.client.try_fund_with_lst(&id, &f.buyer, &f.lst, &1_000),
        Err(Ok(EscrowError::LstCollateralAlreadyRecorded))
    ));
    assert_eq!(
        f.client.try_fund(&id, &f.buyer),
        Err(Ok(EscrowError::AlreadyFunded))
    );

    assert!(f.client.release(&id, &f.buyer, &f.seller));
    assert_eq!(f.client.get_escrow(&id).status, EscrowStatus::Released);

    let settlement = f.client.settle_lst_collateral(&id);
    assert_eq!(settlement.merchant_shares, 1_000);
    assert_eq!(settlement.buyer_shares, 0);
    assert!(f.client.get_lst_collateral(&id).is_none());

    let lst_client = MockLstClient::new(&f.env, &f.lst);
    assert_eq!(lst_client.balance(&f.seller), 1_000);
    assert_eq!(lst_client.balance(&f.buyer), 0);
    assert_eq!(lst_client.balance(&f.contract), 0);
    assert_eq!(
        soroban_sdk::token::Client::new(&f.env, &f.token).balance(&f.seller),
        1_000
    );
}

#[test]
fn partial_refund_settles_lst_collateral_end_to_end() {
    let f = setup();
    let id = f.client.create(
        &f.buyer,
        &f.seller,
        &f.token,
        &1_000,
        &BytesN::from_array(&f.env, &[2; 32]),
        &10_000,
        &None::<BytesN<32>>,
        &None::<soroban_sdk::Symbol>,
    );
    f.client.fund_with_lst(&id, &f.buyer, &f.lst, &1_000);
    f.client.dispute(&id, &f.buyer);

    let request = SplitSettlementRequest {
        escrow_id: id,
        buyer_refund_amount: 500,
        merchant_payout_amount: 500,
        buyer_signature: BytesN::from_array(&f.env, &[0u8; 64]),
        merchant_signature: BytesN::from_array(&f.env, &[0u8; 64]),
    };
    assert!(f.client.settle_partial_refund(&request));
    assert_eq!(
        f.client.get_escrow(&id).status,
        EscrowStatus::SettledWithPartialRefund
    );

    MockLstClient::new(&f.env, &f.lst).set_rate(&(2 * LST_RATE_SCALE));
    let settlement = f.client.settle_lst_collateral(&id);
    assert_eq!(settlement.merchant_shares, 250);
    assert_eq!(settlement.buyer_shares, 750);

    let lst = MockLstClient::new(&f.env, &f.lst);
    assert_eq!(lst.balance(&f.seller), 250);
    assert_eq!(lst.balance(&f.buyer), 750);
    assert_eq!(lst.balance(&f.contract), 0);
    assert_eq!(
        lst.balance(&f.seller) + lst.balance(&f.buyer) + lst.balance(&f.contract),
        1_000
    );
}

#[test]
fn refund_settles_appreciated_lst_collateral_to_buyer() {
    let f = setup();
    let id = f.client.create(
        &f.buyer,
        &f.seller,
        &f.token,
        &1_000,
        &BytesN::from_array(&f.env, &[3; 32]),
        &10_000,
        &None::<BytesN<32>>,
        &None::<soroban_sdk::Symbol>,
    );
    f.client.fund_with_lst(&id, &f.buyer, &f.lst, &1_000);
    assert!(f.client.refund(&id, &f.seller));
    assert_eq!(f.client.get_escrow(&id).status, EscrowStatus::Refunded);

    MockLstClient::new(&f.env, &f.lst).set_rate(&(2 * LST_RATE_SCALE));
    let settlement = f.client.settle_lst_collateral(&id);
    assert_eq!(settlement.merchant_shares, 0);
    assert_eq!(settlement.buyer_shares, 1_000);

    let lst = MockLstClient::new(&f.env, &f.lst);
    assert_eq!(lst.balance(&f.seller), 0);
    assert_eq!(lst.balance(&f.buyer), 1_000);
    assert_eq!(lst.balance(&f.contract), 0);
    assert_eq!(
        lst.balance(&f.seller) + lst.balance(&f.buyer) + lst.balance(&f.contract),
        1_000
    );
}

#[test]
fn cancelled_escrow_settles_slashed_lst_collateral_to_buyer() {
    let f = setup();
    let id = f.client.create(
        &f.buyer,
        &f.seller,
        &f.token,
        &1_000,
        &BytesN::from_array(&f.env, &[4; 32]),
        &10_000,
        &None::<BytesN<32>>,
        &None::<soroban_sdk::Symbol>,
    );
    f.client.fund_with_lst(&id, &f.buyer, &f.lst, &1_000);
    assert!(f.client.cancel_mutual(
        &id,
        &f.buyer,
        &f.seller,
        &soroban_sdk::symbol_short!("testing")
    ));

    MockLstClient::new(&f.env, &f.lst).set_rate(&(LST_RATE_SCALE / 2));
    let settlement = f.client.settle_lst_collateral(&id);
    assert_eq!(settlement.merchant_shares, 0);
    assert_eq!(settlement.buyer_shares, 1_000);

    let lst = MockLstClient::new(&f.env, &f.lst);
    assert_eq!(lst.balance(&f.seller), 0);
    assert_eq!(lst.balance(&f.buyer), 1_000);
    assert_eq!(lst.balance(&f.contract), 0);
    assert_eq!(
        lst.balance(&f.seller) + lst.balance(&f.buyer) + lst.balance(&f.contract),
        1_000
    );
}

/// Issue #832: `SettledWithPartialRefund` must split LST collateral pro rata
/// instead of paying the merchant 100% of the locked principal.
fn partial_record(env: &Env, shares: i128) -> delego_escrow::lst_support::LstCollateralRecord {
    delego_escrow::lst_support::LstCollateralRecord {
        order_id: 1,
        lst_token_address: Address::generate(env),
        initial_share_balance: shares,
        exchange_rate_snapshot: LST_RATE_SCALE,
    }
}

#[test]
fn partial_refund_lst_split_50_50() {
    let env = Env::default();
    let record = partial_record(&env, 1_000);
    // Rate unchanged: the merchant gets exactly half the shares.
    let s = delego_escrow::lst_support::split_pro_rata(&record, LST_RATE_SCALE, 500, 1_000)
        .unwrap();
    assert_eq!(s.merchant_shares, 500);
    assert_eq!(s.buyer_shares, 500);
    assert_eq!(s.merchant_shares + s.buyer_shares, 1_000);
}

#[test]
fn partial_refund_lst_split_70_30_with_yield_to_buyer() {
    let env = Env::default();
    let record = partial_record(&env, 1_000);
    // Shares appreciated 2x: the merchant still receives only 70% of the
    // original value (350 shares); the refund portion and all yield go to the
    // buyer.
    let s = delego_escrow::lst_support::split_pro_rata(
        &record,
        2 * LST_RATE_SCALE,
        700,
        1_000,
    )
    .unwrap();
    assert_eq!(s.merchant_shares, 350);
    assert_eq!(s.buyer_shares, 650);
    assert_eq!(s.merchant_shares + s.buyer_shares, 1_000);
}

#[test]
fn partial_refund_lst_split_rejects_bad_ratio() {
    let env = Env::default();
    let record = partial_record(&env, 1_000);
    assert_eq!(
        delego_escrow::lst_support::split_pro_rata(&record, LST_RATE_SCALE, 1_001, 1_000),
        Err(EscrowError::InvalidAmount)
    );
}

#[test]
fn funding_with_lst_requires_whitelisted_token() {
    let f = setup();
    let non_whitelisted_lst = f.env.register(MockLst, ());
    MockLstClient::new(&f.env, &non_whitelisted_lst).mint(&f.buyer, &1_000);

    let id = f.client.create(
        &f.buyer,
        &f.seller,
        &f.token,
        &1_000,
        &BytesN::from_array(&f.env, &[2; 32]),
        &10_000,
        &None::<BytesN<32>>,
        &None::<soroban_sdk::Symbol>,
    );

    // Attempting to fund with a non-whitelisted LST should fail
    assert!(f
        .client
        .try_fund_with_lst(&id, &f.buyer, &non_whitelisted_lst, &1_000)
        .is_err());
}

#[test]
fn lst_collateral_handles_rate_appreciation() {
    let f = setup();
    let id = f.client.create(
        &f.buyer,
        &f.seller,
        &f.token,
        &1_000,
        &BytesN::from_array(&f.env, &[3; 32]),
        &10_000,
        &None::<BytesN<32>>,
        &None::<soroban_sdk::Symbol>,
    );

    // Fund with LST at initial rate
    let collateral = f.client.fund_with_lst(&id, &f.buyer, &f.lst, &1_000);
    assert_eq!(collateral.exchange_rate_snapshot, LST_RATE_SCALE);

    // Simulate rate appreciation (2x)
    MockLstClient::new(&f.env, &f.lst).set_rate(&(2 * LST_RATE_SCALE));

    // Release and settle
    assert!(f.client.release(&id, &f.buyer, &f.seller));
    
    let settlement = f.client.settle_lst_collateral(&id);
    // All shares go to merchant since it's a full release
    assert_eq!(settlement.merchant_shares, 1_000);
    assert_eq!(settlement.buyer_shares, 0);
}

#[test]
fn lst_collateral_handles_rate_depreciation() {
    let f = setup();
    let id = f.client.create(
        &f.buyer,
        &f.seller,
        &f.token,
        &1_000,
        &BytesN::from_array(&f.env, &[4; 32]),
        &10_000,
        &None::<BytesN<32>>,
        &None::<soroban_sdk::Symbol>,
    );

    // Fund with LST at initial rate
    let collateral = f.client.fund_with_lst(&id, &f.buyer, &f.lst, &1_000);
    assert_eq!(collateral.exchange_rate_snapshot, LST_RATE_SCALE);

    // Simulate rate depreciation (0.5x)
    MockLstClient::new(&f.env, &f.lst).set_rate(&(LST_RATE_SCALE / 2));

    // Release and settle - merchant still gets all shares despite depreciation
    assert!(f.client.release(&id, &f.buyer, &f.seller));
    
    let settlement = f.client.settle_lst_collateral(&id);
    assert_eq!(settlement.merchant_shares, 1_000);
    assert_eq!(settlement.buyer_shares, 0);
}

#[test]
fn partial_refund_lst_split_80_20_with_yield() {
    let env = Env::default();
    let record = partial_record(&env, 1_000);
    
    // Rate increased 1.5x, merchant gets 80% of original value
    let s = delego_escrow::lst_support::split_pro_rata(
        &record,
        (LST_RATE_SCALE * 3) / 2, // 1.5x rate
        800,
        1_000,
    )
    .unwrap();
    
    // Merchant gets 80% of shares (adjusted for rate): 800 / 1.5 ≈ 533
    // Buyer gets remaining shares plus yield
    assert_eq!(s.merchant_shares, 533);
    assert_eq!(s.buyer_shares, 467);
    assert_eq!(s.merchant_shares + s.buyer_shares, 1_000);
}

#[test]
fn cannot_settle_lst_collateral_before_release() {
    let f = setup();
    let id = f.client.create(
        &f.buyer,
        &f.seller,
        &f.token,
        &1_000,
        &BytesN::from_array(&f.env, &[5; 32]),
        &10_000,
        &None::<BytesN<32>>,
        &None::<soroban_sdk::Symbol>,
    );

    // Fund with LST
    f.client.fund_with_lst(&id, &f.buyer, &f.lst, &1_000);

    // Attempting to settle before release should fail
    assert!(f.client.try_settle_lst_collateral(&id).is_err());

    // After release, settlement should succeed
    assert!(f.client.release(&id, &f.buyer, &f.seller));
    assert!(f.client.try_settle_lst_collateral(&id).is_ok());
}
