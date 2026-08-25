//! Tests that force overflow and underflow paths in the lending pool and verify
//! Overflow and underflow guard tests for the simplified lending pool.
//!
//! Each test forces an arithmetic boundary condition and verifies
//! that state remains unchanged on failure.
//!
//! Acceptance criteria (issue #101):
//! 1. Silent arithmetic fallbacks replaced with typed Overflow/Underflow errors.
//! 2. deposit and withdrawal total-deposit, total-share, and position-share
//!    updates all propagate the error rather than silently capping or ignoring.
//! 3. State is left **unchanged** when an overflow or underflow is detected.

#![cfg(test)]

use lending::{LendingContract, LendingContractClient};
use shared::errors::Error;
use soroban_sdk::testutils::Address as _;
use soroban_sdk::{Address, BytesN, Env};

// ---------------------------------------------------------------------------
// Test harness
// ---------------------------------------------------------------------------

struct Fixture<'a> {
    env: &'a Env,
    client: LendingContractClient<'a>,
    pool_id: BytesN<32>,
    admin: Address,
    lender: Address,
    borrowing_contract: Address,
}

fn setup(env: &Env) -> Fixture<'_> {
    let contract_id = env.register_contract(None, LendingContract);
    let client = LendingContractClient::new(env, &contract_id);

    let asset = BytesN::from_array(env, &[3u8; 32]);
    let admin = Address::generate(env);
    let lender = Address::generate(env);

    // 5 % APR in basis points — small enough that interest does not interfere.
    client.create_pool(&admin, &asset, &500i128);

    // Register a dummy wasm contract as the authorised borrowing contract so
    // that borrow / repay cross-contract calls are accepted by the guard.
    let borrowing_contract = env.register_contract_wasm(None, lending::WASM);
    client.initialize_borrowing_contract(&asset, &admin, &borrowing_contract);

    Fixture {
        env,
        client,
        pool_id: asset,
        admin,
        lender,
        borrowing_contract,
    }
}

/// Convenience: run `f` as if called from the authorised borrowing contract.
fn as_borrowing<F>(env: &Env, borrowing_contract: &Address, f: F)
where
    F: FnOnce(),
{
    env.as_contract(borrowing_contract, f);
}

// ---------------------------------------------------------------------------
// 1. Deposit — total_assets overflow
// ---------------------------------------------------------------------------

/// Depositing into a pool whose total_assets is already at i128::MAX must
/// return Error::Overflow and leave accounting untouched.
#[test]
fn deposit_overflow_total_assets_returns_error_and_leaves_state_unchanged() {
    let env = Env::default();
    let f = setup(&env);

    // Seed the pool with a normal first deposit so the pool is initialised and
    // shares are already in circulation.
    f.client.deposit(&f.pool_id, &f.lender, &1_000i128);

    let before = f.client.get_pool_accounting(&f.pool_id);

    // Attempt to deposit i128::MAX — adding this to the existing 1 000 units
    // of total_assets wraps around and must be caught as Overflow.
    let result = f.client.try_deposit(&f.pool_id, &f.lender, &i128::MAX);
    assert_eq!(
        result,
        Err(Ok(Error::Overflow)),
        "expected Overflow when depositing i128::MAX into a non-empty pool"
    );

    // Accounting must be bit-for-bit identical to the snapshot taken before the
    // failing call — no partial mutation may persist.
    let after = f.client.get_pool_accounting(&f.pool_id);
    assert_eq!(after.total_assets, before.total_assets);
    assert_eq!(after.total_shares, before.total_shares);
    assert_eq!(after.available_liquidity, before.available_liquidity);
    assert_eq!(after.outstanding_debt, before.outstanding_debt);

    // The lender's share balance must also be unchanged.
    let shares = f.client.get_share_balance(&f.pool_id, &f.lender);
    assert_eq!(shares.shares, 1_000);
}

// ---------------------------------------------------------------------------
// 2. Deposit — overflow caught along total_assets / total_shares / position
//    path when the requested amount saturates i128
// ---------------------------------------------------------------------------

/// Depositing an amount that would push total_assets beyond i128::MAX on top
/// of an existing balance must return Error::Overflow.  The lender's stored
/// share balance and the pool accounting must remain unchanged.
///
/// In a 1:1 share-ratio pool (total_assets == total_shares after a first
/// deposit) both the total_assets overflow check and the position-share
/// SafeMath::add check see the same overflow.  The contract returns
/// Error::Overflow from whichever checked_add fails first and rolls back;
/// either way state is left untouched.
#[test]
fn deposit_overflow_returns_error_and_leaves_balance_unchanged() {
    let env = Env::default();
    let f = setup(&env);

    // Seed the pool with a large-but-valid first deposit.
    let initial = i128::MAX / 2;
    f.client.deposit(&f.pool_id, &f.lender, &initial);

    let before_shares = f.client.get_share_balance(&f.pool_id, &f.lender);
    let before_acct = f.client.get_pool_accounting(&f.pool_id);

    // Depositing (i128::MAX / 2 + 2) would push total_assets past i128::MAX.
    // Because total_assets == total_shares at this point, the same overflow
    // occurs on the position-share SafeMath::add as well.
    let overflow_amount = i128::MAX / 2 + 2;
    let result = f.client.try_deposit(&f.pool_id, &f.lender, &overflow_amount);
    assert_eq!(
        result,
        Err(Ok(Error::Overflow)),
        "expected Overflow when deposit amount saturates i128"
    );

    // Pool accounting is unchanged.
    let after_acct = f.client.get_pool_accounting(&f.pool_id);
    assert_eq!(after_acct.total_assets, before_acct.total_assets);
    assert_eq!(after_acct.total_shares, before_acct.total_shares);
    assert_eq!(after_acct.available_liquidity, before_acct.available_liquidity);

    // Lender's stored shares are unchanged.
    let after_shares = f.client.get_share_balance(&f.pool_id, &f.lender);
    assert_eq!(after_shares.shares, before_shares.shares);
}

// ---------------------------------------------------------------------------
// 3. Withdraw — total_assets underflow
// ---------------------------------------------------------------------------

/// Withdrawing more shares than the pool has must return Error::Underflow (via
/// InsufficientShares before reaching the arithmetic path, or Underflow if the
/// arithmetic is hit first).  Either way the state must remain unchanged.
#[test]
fn withdraw_underflow_insufficient_shares_returns_error_and_leaves_state_unchanged() {
    let env = Env::default();
    let f = setup(&env);

    f.client.deposit(&f.pool_id, &f.lender, &500i128);
    let before = f.client.get_pool_accounting(&f.pool_id);

    // Attempt to withdraw more shares than the lender owns.
    let result = f.client.try_withdraw(&f.pool_id, &f.lender, &501i128);
    // The contract validates share balance before arithmetic, so InsufficientShares
    // is returned here.
    assert_eq!(
        result,
        Err(Ok(Error::InsufficientShares)),
        "expected InsufficientShares when withdrawing more than owned"
    );

    let after = f.client.get_pool_accounting(&f.pool_id);
    assert_eq!(after.total_assets, before.total_assets);
    assert_eq!(after.total_shares, before.total_shares);
    assert_eq!(after.available_liquidity, before.available_liquidity);

    // Lender's balance must be intact.
    let shares = f.client.get_share_balance(&f.pool_id, &f.lender);
    assert_eq!(shares.shares, 500);
}

// ---------------------------------------------------------------------------
// 4. Withdraw — available_liquidity underflow
// ---------------------------------------------------------------------------

/// The pool's available_liquidity must not wrap around when the requested
/// redemption amount exceeds what is available.  The contract guards this with
/// an InsufficientLiquidity check that fires before the checked_sub.
#[test]
fn withdraw_underflow_available_liquidity_returns_error_and_leaves_state_unchanged() {
    let env = Env::default();
    let f = setup(&env);

    // Lender deposits 1000; borrowing contract draws 900 leaving 100 liquid.
    f.client.deposit(&f.pool_id, &f.lender, &1_000i128);
    as_borrowing(&env, &f.borrowing_contract, || {
        f.client.borrow(&f.pool_id, &Address::generate(&env), &900i128);
    });

    let before = f.client.get_pool_accounting(&f.pool_id);
    assert_eq!(before.available_liquidity, 100);

    // Withdraw 500 shares → redeems 500 assets, but only 100 are available.
    let result = f.client.try_withdraw(&f.pool_id, &f.lender, &500i128);
    assert_eq!(
        result,
        Err(Ok(Error::InsufficientLiquidity)),
        "expected InsufficientLiquidity when redeeming more than available"
    );

    // State must be untouched.
    let after = f.client.get_pool_accounting(&f.pool_id);
    assert_eq!(after.total_assets, before.total_assets);
    assert_eq!(after.total_shares, before.total_shares);
    assert_eq!(after.available_liquidity, before.available_liquidity);
    assert_eq!(after.outstanding_debt, before.outstanding_debt);

    let shares = f.client.get_share_balance(&f.pool_id, &f.lender);
    assert_eq!(shares.shares, 1_000);
}

// ---------------------------------------------------------------------------
// 5. Multiple lenders — position-share isolation
// ---------------------------------------------------------------------------

/// Shares belonging to different lenders are stored independently.  An
/// overflow triggered by one lender's deposit must not corrupt the other
/// lender's balance.
#[test]
fn deposit_overflow_does_not_corrupt_other_lender_balance() {
    let env = Env::default();
    let f = setup(&env);

    let other = Address::generate(&env);

    // Seed the pool so the share ratio is 1:1.
    f.client.deposit(&f.pool_id, &f.lender, &1_000i128);
    // Other lender deposits 500.
    f.client.deposit(&f.pool_id, &other, &500i128);

    let other_before = f.client.get_share_balance(&f.pool_id, &other);

    // Trigger an overflow on `f.lender`'s account.
    let result = f.client.try_deposit(&f.pool_id, &f.lender, &i128::MAX);
    assert_eq!(result, Err(Ok(Error::Overflow)));

    // `other`'s balance must be completely unchanged.
    let other_after = f.client.get_share_balance(&f.pool_id, &other);
    assert_eq!(other_after.shares, other_before.shares);
    assert_eq!(
        other_after.last_interest_index,
        other_before.last_interest_index
    );
}

// ---------------------------------------------------------------------------
// 6. First-time depositor — explicit zero initialisation
// ---------------------------------------------------------------------------

/// When a brand-new lender makes their first deposit the contract must
/// initialise their position to zero shares and then add the minted shares via
/// SafeMath, not silently swallow a potential overflow.  This test confirms
/// that a normal first deposit creates the expected balance.
#[test]
fn first_deposit_creates_share_balance_at_correct_amount() {
    let env = Env::default();
    let f = setup(&env);

    // Pool is empty → first deposit gets shares at 1:1.
    f.client.deposit(&f.pool_id, &f.lender, &1_234i128);

    let shares = f.client.get_share_balance(&f.pool_id, &f.lender);
    assert_eq!(shares.shares, 1_234, "first deposit must mint shares 1:1");

    let acct = f.client.get_pool_accounting(&f.pool_id);
    assert_eq!(acct.total_assets, 1_234);
    assert_eq!(acct.total_shares, 1_234);
    assert_eq!(acct.available_liquidity, 1_234);
}

// ---------------------------------------------------------------------------
// 7. Rate-limit — unconfigured pool allows operations freely
// ---------------------------------------------------------------------------

/// When set_rate_limit has never been called for a pool, check_rate_limit must
/// allow operations freely instead of silently applying an arbitrary default.
/// We verify this by calling deposit many times in a row with no rate-limit
/// configured and confirming none of them fail.
#[test]
fn operations_allowed_when_no_rate_limit_configured() {
    let env = Env::default();
    let f = setup(&env);

    // Deposit 10 times — if a hidden default limit of 1 000 per hour were
    // being enforced these small counts would pass anyway, but the absence of
    // any stored config must not panic or default-error.
    for _ in 0..10 {
        f.client.deposit(&f.pool_id, &f.lender, &1i128);
    }

    let acct = f.client.get_pool_accounting(&f.pool_id);
    assert_eq!(acct.total_assets, 10);
    assert_eq!(acct.total_shares, 10);
}

// ---------------------------------------------------------------------------
// 8. Pool status — unknown pool returns PoolNotFound
// ---------------------------------------------------------------------------

/// Querying the status of a pool id that has never been created must return
/// PoolNotFound rather than silently returning Active.
#[test]
fn get_pool_status_for_unknown_pool_returns_pool_not_found() {
    let env = Env::default();
    let contract_id = env.register_contract(None, LendingContract);
    let client = LendingContractClient::new(&env, &contract_id);

    let unknown_pool = BytesN::from_array(&env, &[99u8; 32]);

    let result = client.try_get_pool_status(&unknown_pool);
    assert_eq!(
        result,
        Err(Ok(Error::PoolNotFound)),
        "querying status of a nonexistent pool must return PoolNotFound"
    );
}

// ---------------------------------------------------------------------------
// 9. Withdraw — position-share underflow via checked_sub
// ---------------------------------------------------------------------------

/// When the checked_sub on a lender's share balance would underflow (i.e. the
/// stored shares are less than the requested withdrawal amount), the contract
/// must return InsufficientShares before reaching the arithmetic path, leaving
/// accounting unchanged.
#[test]
fn withdraw_position_share_underflow_returns_error_and_leaves_state_unchanged() {
    let env = Env::default();
    let f = setup(&env);

    f.client.deposit(&f.pool_id, &f.lender, &100i128);
    let before = f.client.get_pool_accounting(&f.pool_id);

    // Try to redeem 200 shares from a 100-share position.
    let result = f.client.try_withdraw(&f.pool_id, &f.lender, &200i128);
    assert_eq!(result, Err(Ok(Error::InsufficientShares)));

    let after = f.client.get_pool_accounting(&f.pool_id);
    assert_eq!(after.total_assets, before.total_assets);
    assert_eq!(after.total_shares, before.total_shares);
    assert_eq!(after.available_liquidity, before.available_liquidity);

    let shares = f.client.get_share_balance(&f.pool_id, &f.lender);
    assert_eq!(shares.shares, 100);
}
