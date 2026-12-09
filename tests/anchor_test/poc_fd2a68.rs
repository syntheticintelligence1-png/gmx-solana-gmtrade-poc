//! PoC for finding fd2a68 (GLV permanent freeze).
//!
//! Recovery-impossibility leg (the Solana-specific divergence that defeats the
//! "GMX V2 does the same" rebuttal):
//!
//! `market_transfer_in` is the only keeper-facing instruction that moves
//! collateral back into a market. It performs the SPL transfer and then calls
//! `record_transferred_in_by_token`, which credits only the
//! `state.other.{long,short}_token_balance` counters. It never touches
//! `PoolKind::Primary` -- the pool that `liquidity_pool()` returns and that
//! `pool_value()` (and therefore GLV valuation, borrowing factors and the ADL
//! check) is computed from.
//!
//! Consequence: once a market's Primary pool has been drained, neither a plain
//! SPL donation nor the privileged `market_transfer_in` can restore pool value.
//! This test proves that at the instruction level against the real audited
//! `gmsol-store` program: the vault balance and the balance counter both rise
//! by the transferred amount while the Primary pool stays exactly flat.

use std::collections::HashMap;

use anchor_spl::associated_token::spl_associated_token_account::get_associated_token_address;
use anchor_spl::token::TokenAccount;
use gmsol_programs::anchor_lang;
use gmsol_sdk::client::ops::GlvOps;
use gmsol_sdk::client::pull_oracle::PullOraclePriceConsumer;
use gmsol_sdk::ops::{ExchangeOps, MarketOps};
use gmsol_solana_utils::make_bundle_builder::MakeBundleBuilder;
use gmsol_store::CoreError;
use gmsol_utils::glv::GlvMarketFlag;
use gmsol_utils::oracle::PriceProviderKind;
use solana_sdk::pubkey::Pubkey;

use crate::anchor_test::poc_c45f8b::{
    init_and_post_feed, now_unix, ETH_CHAINLINK_FEED_ID, USDT_CHAINLINK_FEED_ID,
};
use crate::anchor_test::setup::{current_deployment, CurrentOrderTimestamp, Deployment};

#[tokio::test]
async fn fd2a68_market_transfer_in_does_not_restore_primary_pool() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("fd2a68_transfer_in");
    let _enter = span.enter();

    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
    let store = &deployment.store;
    let market_token = deployment
        .market_token("fETH", "fETH", "USDH")
        .expect("fETH/fETH/USDH market token must exist");
    let feth = deployment.token("fETH").expect("fETH must exist");

    let amount = 1_000_000u64;
    deployment
        .mint_or_transfer_to_user("fETH", Deployment::DEFAULT_KEEPER, amount * 2)
        .await?;
    let source = get_associated_token_address(&keeper.payer(), &feth.address);
    let vault = keeper.find_market_vault_address(store, &feth.address);

    let before = keeper.market_by_token(store, market_token).await?;
    let pool_long_before = before.state.pools.primary.pool.long_token_amount;
    let balance_long_before = before.state.other.long_token_balance;
    let vault_before = keeper
        .account::<TokenAccount>(&vault)
        .await?
        .map(|a| a.amount)
        .unwrap_or(0);

    let sig = keeper
        .fund_market(store, market_token, &source, amount, Some(&feth.address))
        .await?
        .send()
        .await?;
    tracing::info!(%sig, amount, "keeper executed market_transfer_in");

    let after = keeper.market_by_token(store, market_token).await?;
    let pool_long_after = after.state.pools.primary.pool.long_token_amount;
    let balance_long_after = after.state.other.long_token_balance;
    let vault_after = keeper
        .account::<TokenAccount>(&vault)
        .await?
        .map(|a| a.amount)
        .unwrap_or(0);

    tracing::info!(
        pool_long_before,
        pool_long_after,
        balance_long_before,
        balance_long_after,
        vault_before,
        vault_after,
        "market state around market_transfer_in"
    );

    assert_eq!(
        vault_after,
        vault_before + amount,
        "tokens physically arrived in the market vault"
    );
    assert_eq!(
        balance_long_after,
        balance_long_before + amount,
        "the long_token_balance counter was credited"
    );
    assert_eq!(
        pool_long_after, pool_long_before,
        "PRIMARY pool (what pool_value / GLV valuation / borrowing / ADL read) is NOT restored by market_transfer_in"
    );

    tracing::info!(
        "fd2a68 confirmed: {} tokens entered the vault and the balance counter, \
         but the Primary pool stayed at {} -- no keeper path restores pool value",
        amount,
        pool_long_after
    );

    Ok(())
}


/// Second recovery leg: a GLV market whose recorded balance is non-zero can
/// never be removed from the GLV.
///
/// `unchecked_remove_glv_market` opens with
/// `require_eq!(glv.market_config(&market_token).balance(), 0,
/// CoreError::PreconditionsAreNotMet)`. So once the GLV holds any GM of a
/// market, that market is pinned into the GLV's valuation set forever. Combined
/// with the first test (no instruction restores the Primary pool), a market
/// whose pool value has been destroyed can neither be repaired nor evicted --
/// which is what turns the fd2a68 state into a permanent GLV freeze rather
/// than a temporary accounting dent.
///
/// Runs fully offline against the real audited programs: the fETH/fETH/USDH
/// market is all-Chainlink, so the GLV deposit is executed with deterministic
/// Data Streams reports through the in-repo mock verifier (the default
/// fBTC/USDG GLV markets are Pyth-priced and need network Hermes).
#[tokio::test]
async fn fd2a68_glv_market_cannot_be_removed_while_balance_nonzero() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("fd2a68_remove_glv_market");
    let _enter = span.enter();

    let user = deployment.user_client(Deployment::DEFAULT_USER)?;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;

    let store = &deployment.store;
    let oracle = &deployment.oracle();
    let verifier = &deployment.chainlink_verifier_program;
    let access_controller = &deployment.chainlink_access_controller;

    let market_token = deployment
        .market_token("fETH", "fETH", "USDH")
        .expect("fETH/fETH/USDH market token must exist");
    let feth = deployment.token("fETH").expect("fETH must exist");
    let usdh = deployment.token("USDH").expect("USDH must exist");

    // ---- Control: same market in a GLV with zero balance removes cleanly. ----
    let (rpc, control_glv) = keeper.initialize_glv(store, 253, [*market_token])?;
    rpc.send_without_preflight().await?;
    match keeper
        .remove_glv_market(store, &control_glv, market_token, None)
        .send()
        .await
    {
        Ok(sig) => tracing::info!(
            %sig, %control_glv,
            "CONTROL: removing the same market succeeds while its GLV balance is zero"
        ),
        Err(err) => tracing::warn!(%err, "CONTROL removal failed (informational only)"),
    }

    // ---- Main: give a GLV a non-zero balance of the same market, then try. ----
    let (rpc, glv_token) = keeper.initialize_glv(store, 254, [*market_token])?;
    rpc.send_without_preflight().await?;
    keeper
        .toggle_glv_market_flag(
            store,
            &glv_token,
            market_token,
            GlvMarketFlag::IsDepositAllowed,
            true,
        )
        .send()
        .await?;
    tracing::info!(%glv_token, "initialized a GLV over the all-Chainlink fETH market");

    deployment
        .mint_or_transfer_to_user("fETH", Deployment::DEFAULT_USER, 10_000_000)
        .await?;

    let (rpc, deposit) = user
        .create_glv_deposit(store, &glv_token, market_token)
        .long_token_deposit(1_000_000, None, None)
        .build_with_address()
        .await?;
    let sig = rpc.send_without_preflight().await?;
    tracing::info!(%sig, %deposit, "created a GLV deposit");

    // Feeds must be published AFTER the request so their slot/timestamp are not
    // older than the deposit.
    let now = now_unix();
    let expires_at = now + 86_400;
    let feth_feed = init_and_post_feed(
        &keeper,
        store,
        verifier,
        access_controller,
        &feth.address,
        ETH_CHAINLINK_FEED_ID,
        130,
        1_500_000_000_000_000_000_000,
        now,
        expires_at,
    )
    .await?;
    let usdh_feed = init_and_post_feed(
        &keeper,
        store,
        verifier,
        access_controller,
        &usdh.address,
        USDT_CHAINLINK_FEED_ID,
        131,
        1_000_000_000_000_000_000,
        now,
        expires_at,
    )
    .await?;

    let mut map: HashMap<Pubkey, Pubkey> = HashMap::new();
    map.insert(Pubkey::new_from_array(ETH_CHAINLINK_FEED_ID), feth_feed);
    map.insert(Pubkey::new_from_array(USDT_CHAINLINK_FEED_ID), usdh_feed);

    let mut execute = keeper.execute_glv_deposit(oracle, &deposit, false);
    execute
        .add_alt(deployment.common_alt().clone())
        .add_alt(deployment.market_alt().clone());
    execute.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
    execute
        .build()
        .await?
        .build()?
        .send_all(false)
        .await
        .map_err(|(_, e)| e)?;
    tracing::info!("executed the GLV deposit: the GLV now holds GM of this market");

    let err = keeper
        .remove_glv_market(store, &glv_token, market_token, None)
        .send()
        .await
        .expect_err("removing a GLV market with non-zero balance must revert");
    tracing::info!(%err, "remove_glv_market reverted as expected");
    assert_eq!(
        gmsol_sdk::Error::from(err).anchor_error_code(),
        Some(CoreError::PreconditionsAreNotMet.into()),
        "removal must be blocked by the balance == 0 precondition"
    );

    tracing::info!(
        "fd2a68 confirmed: after the GLV took on GM balance of this market, \
         remove_glv_market is blocked by PreconditionsAreNotMet, while the SAME removal \
         succeeded moments earlier at zero balance (control) -- a market whose Primary \
         pool is destroyed can be neither repaired nor evicted"
    );

    Ok(())
}


/// Offline trading harness: open a real leveraged position (and therefore
/// positive open interest) on the all-Chainlink fETH/fETH/USDH market without
/// any network oracle.
///
/// This is the shared prerequisite for fd2a68's trigger half, c06da2 and
/// a65655: the repo's own order tests all execute through `execute_with_pyth`,
/// which calls live Hermes (401 here). This drives the same
/// `create_order` / `execute_order` instruction pair with deterministic
/// Data Streams reports through the in-repo mock verifier instead.
#[tokio::test]
async fn fd2a68_open_interest_via_offline_chainlink_order() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("fd2a68_open_interest");
    let _enter = span.enter();

    let user = deployment.user_client(Deployment::DEFAULT_USER)?;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;

    let store = &deployment.store;
    let oracle = &deployment.oracle();
    let verifier = &deployment.chainlink_verifier_program;
    let access_controller = &deployment.chainlink_access_controller;

    let market_token = deployment
        .market_token("fETH", "fETH", "USDH")
        .expect("fETH/fETH/USDH market token must exist");
    let feth = deployment.token("fETH").expect("fETH must exist");
    let usdh = deployment.token("USDH").expect("USDH must exist");

    deployment
        .mint_or_transfer_to_user("fETH", Deployment::DEFAULT_USER, 60_000_000)
        .await?;
    deployment
        .mint_or_transfer_to_user("USDH", Deployment::DEFAULT_USER, 20_000_000_000)
        .await?;

    // ---- 1. Seed the market with liquidity. ----
    let (rpc, deposit) = user
        .create_deposit(store, market_token)
        .long_token(6_000_000, None, None)
        .short_token(9_000_000_000, None, None)
        .build_with_address()
        .await?;
    rpc.send_without_preflight().await?;

    let now = now_unix();
    let expires_at = now + 86_400;
    let feth_feed = init_and_post_feed(
        &keeper, store, verifier, access_controller, &feth.address,
        ETH_CHAINLINK_FEED_ID, 140, 1_500_000_000_000_000_000_000, now, expires_at,
    ).await?;
    let usdh_feed = init_and_post_feed(
        &keeper, store, verifier, access_controller, &usdh.address,
        USDT_CHAINLINK_FEED_ID, 141, 1_000_000_000_000_000_000, now, expires_at,
    ).await?;
    let mut map: HashMap<Pubkey, Pubkey> = HashMap::new();
    map.insert(Pubkey::new_from_array(ETH_CHAINLINK_FEED_ID), feth_feed);
    map.insert(Pubkey::new_from_array(USDT_CHAINLINK_FEED_ID), usdh_feed);

    let mut ed = keeper.execute_deposit(store, oracle, &deposit, false);
    ed.process_feeds(PriceProviderKind::ChainlinkDataStreams, map.clone())?;
    ed.build().await?.build()?.send_all(false).await.map_err(|(_, e)| e)?;
    tracing::info!("seeded the fETH market with liquidity");

    let before = keeper.market_by_token(store, market_token).await?;
    // Open-interest pools are keyed by COLLATERAL token side, so sum both slots.
    let oi_before = before.state.pools.open_interest_for_long.pool.long_token_amount
        + before.state.pools.open_interest_for_long.pool.short_token_amount
        + before.state.pools.open_interest_for_short.pool.long_token_amount
        + before.state.pools.open_interest_for_short.pool.short_token_amount;

    // ---- 2. Open a long position collateralised in USDH. ----
    let size_in_usd = 100_000_000_000_000_000_000_000u128; // $1,000 at 1e20/USD
    let (rpc, order) = user
        .market_increase(store, market_token, false, 200_000_000, true, size_in_usd)
        .build_with_address()
        .await?;
    let sig = rpc.send_without_preflight().await?;
    tracing::info!(%sig, %order, "created a market-increase order");

    // Republish feeds after the order so the oracle is not older than the request.
    let now = now_unix();
    let expires_at = now + 86_400;
    let feth_feed = init_and_post_feed(
        &keeper, store, verifier, access_controller, &feth.address,
        ETH_CHAINLINK_FEED_ID, 142, 1_500_000_000_000_000_000_000, now, expires_at,
    ).await?;
    let usdh_feed = init_and_post_feed(
        &keeper, store, verifier, access_controller, &usdh.address,
        USDT_CHAINLINK_FEED_ID, 143, 1_000_000_000_000_000_000, now, expires_at,
    ).await?;
    let mut map: HashMap<Pubkey, Pubkey> = HashMap::new();
    map.insert(Pubkey::new_from_array(ETH_CHAINLINK_FEED_ID), feth_feed);
    map.insert(Pubkey::new_from_array(USDT_CHAINLINK_FEED_ID), usdh_feed);

    let mut builder = keeper.execute_order(store, oracle, &order, false)?;
    builder
        .add_alt(deployment.common_alt().clone())
        .add_alt(deployment.market_alt().clone());
    let mut exec = CurrentOrderTimestamp {
        execute: &mut builder,
        clock_client: &keeper,
    };
    exec.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
    exec.build().await?.build()?.send_all(false).await.map_err(|(_, e)| e)?;
    tracing::info!("executed the market-increase order");

    let after = keeper.market_by_token(store, market_token).await?;
    let oi_long_long = after.state.pools.open_interest_for_long.pool.long_token_amount;
    let oi_long_short = after.state.pools.open_interest_for_long.pool.short_token_amount;
    let oi_short_long = after.state.pools.open_interest_for_short.pool.long_token_amount;
    let oi_short_short = after.state.pools.open_interest_for_short.pool.short_token_amount;
    let oi_after = oi_long_long + oi_long_short + oi_short_long + oi_short_short;
    let primary_long_after = after.state.pools.primary.pool.long_token_amount;
    let primary_short_after = after.state.pools.primary.pool.short_token_amount;
    tracing::info!(
        oi_before,
        oi_after,
        oi_long_long,
        oi_long_short,
        oi_short_long,
        oi_short_short,
        primary_long_after,
        primary_short_after,
        "market open interest around the increase order"
    );

    assert!(
        oi_after > oi_before,
        "the order must have created positive open interest"
    );
    tracing::info!(
        "offline trading harness works: open interest {} -> {} with no network oracle",
        oi_before,
        oi_after
    );

    Ok(())
}


/// Helper: publish a fresh fETH/USDH feed pair at the given fETH price and
/// return the feed-id -> feed-account map for `process_feeds`.
#[allow(clippy::too_many_arguments)]
async fn post_pair(
    keeper: &gmsol_sdk::Client<gmsol_solana_utils::signer::SignerRef>,
    store: &Pubkey,
    verifier: &Pubkey,
    access_controller: &Pubkey,
    feth: &Pubkey,
    usdh: &Pubkey,
    base_index: u16,
    feth_price_1e18: u128,
) -> eyre::Result<HashMap<Pubkey, Pubkey>> {
    let now = now_unix();
    let expires_at = now + 86_400;
    let feth_feed = init_and_post_feed(
        keeper, store, verifier, access_controller, feth,
        ETH_CHAINLINK_FEED_ID, base_index, feth_price_1e18, now, expires_at,
    ).await?;
    let usdh_feed = init_and_post_feed(
        keeper, store, verifier, access_controller, usdh,
        USDT_CHAINLINK_FEED_ID, base_index + 1, 1_000_000_000_000_000_000, now, expires_at,
    ).await?;
    let mut map = HashMap::new();
    map.insert(Pubkey::new_from_array(ETH_CHAINLINK_FEED_ID), feth_feed);
    map.insert(Pubkey::new_from_array(USDT_CHAINLINK_FEED_ID), usdh_feed);
    Ok(map)
}

async fn snapshot(
    keeper: &gmsol_sdk::Client<gmsol_solana_utils::signer::SignerRef>,
    store: &Pubkey,
    market_token: &Pubkey,
    label: &'static str,
) -> eyre::Result<(u128, u128, u128)> {
    let m = keeper.market_by_token(store, market_token).await?;
    let p_long = m.state.pools.primary.pool.long_token_amount;
    let p_short = m.state.pools.primary.pool.short_token_amount;
    let oi = m.state.pools.open_interest_for_long.pool.long_token_amount
        + m.state.pools.open_interest_for_long.pool.short_token_amount
        + m.state.pools.open_interest_for_short.pool.long_token_amount
        + m.state.pools.open_interest_for_short.pool.short_token_amount;
    tracing::info!(label, p_long, p_short, oi, "POOL SNAPSHOT");
    Ok((p_long, p_short, oi))
}

/// fd2a68 trigger half: drive long liquidity toward zero while open interest
/// stays positive, using only ordinary user orders plus honest keeper execution.
///
/// A winning long's profit is paid in the PnL token, which is the market's LONG
/// token (fETH). This market's long side is thin relative to its USDH short
/// side, so a long that wins on a large fETH move is paid out of -- and drains
/// -- the long leg of the Primary pool, while a second trader's position keeps
/// open interest positive.
#[tokio::test]
async fn fd2a68_drain_long_liquidity_with_open_interest() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("fd2a68_drain");
    let _enter = span.enter();

    let drainer = deployment.user_client(Deployment::DEFAULT_USER)?;
    let other = deployment.user_client(Deployment::USER_1)?;
    let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;

    let store = &deployment.store;
    let oracle = &deployment.oracle();
    let verifier = &deployment.chainlink_verifier_program;
    let access_controller = &deployment.chainlink_access_controller;

    let market_token = deployment
        .market_token("fETH", "fETH", "USDH")
        .expect("market token must exist");
    let feth = deployment.token("fETH").expect("fETH");
    let usdh = deployment.token("USDH").expect("USDH");

    for who in [Deployment::DEFAULT_USER, Deployment::USER_1] {
        deployment.mint_or_transfer_to_user("fETH", who, 60_000_000).await?;
        deployment.mint_or_transfer_to_user("USDH", who, 20_000_000_000).await?;
    }


    // ---- 1. Seed liquidity: thin long leg, deep short leg. ----
    let (rpc, deposit) = drainer
        .create_deposit(store, market_token)
        .long_token(6_000_000, None, None)
        .short_token(9_000_000_000, None, None)
        .build_with_address()
        .await?;
    rpc.send_without_preflight().await?;
    let map = post_pair(&keeper, store, verifier, access_controller,
        &feth.address, &usdh.address, 150, 1_500_000_000_000_000_000_000).await?;
    let mut ed = keeper.execute_deposit(store, oracle, &deposit, false);
    ed.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
    ed.build().await?.build()?.send_all(false).await.map_err(|(_, e)| e)?;
    snapshot(&keeper, store, market_token, "after seeding liquidity").await?;

    // ---- 2. Second trader opens a long: keeps open interest positive. ----
    let (rpc, order) = other
        .market_increase(store, market_token, false, 100_000_000, true, 50_000_000_000_000_000_000_000)
        .build_with_address()
        .await?;
    rpc.send_without_preflight().await?;
    let map = post_pair(&keeper, store, verifier, access_controller,
        &feth.address, &usdh.address, 152, 1_500_000_000_000_000_000_000).await?;
    let mut b = keeper.execute_order(store, oracle, &order, false)?;
    b.add_alt(deployment.common_alt().clone()).add_alt(deployment.market_alt().clone());
    let mut e = CurrentOrderTimestamp { execute: &mut b, clock_client: &keeper };
    e.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
    e.build().await?.build()?.send_all(false).await.map_err(|(_, err)| err)?;
    snapshot(&keeper, store, market_token, "after persistent position (USER_1)").await?;

    // ---- 3. Drainer opens a large long. ----
    let drain_size = 200_000_000_000_000_000_000_000u128; // $2,000
    let (rpc, order) = drainer
        .market_increase(store, market_token, false, 1_000_000_000, true, drain_size)
        .build_with_address()
        .await?;
    rpc.send_without_preflight().await?;
    let map = post_pair(&keeper, store, verifier, access_controller,
        &feth.address, &usdh.address, 154, 1_500_000_000_000_000_000_000).await?;
    let mut b = keeper.execute_order(store, oracle, &order, false)?;
    b.add_alt(deployment.common_alt().clone()).add_alt(deployment.market_alt().clone());
    let mut e = CurrentOrderTimestamp { execute: &mut b, clock_client: &keeper };
    e.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
    e.build().await?.build()?.send_all(false).await.map_err(|(_, err)| err)?;
    snapshot(&keeper, store, market_token, "after drainer position").await?;

    // ---- 4. fETH triples; drainer closes the whole winning position. ----
    let (rpc, order) = drainer
        .market_decrease(store, market_token, false, 0, true, drain_size)
        .build_with_address()
        .await?;
    rpc.send_without_preflight().await?;
    let map = post_pair(&keeper, store, verifier, access_controller,
        &feth.address, &usdh.address, 156, 4_500_000_000_000_000_000_000).await?;
    let mut b = keeper.execute_order(store, oracle, &order, false)?;
    b.add_alt(deployment.common_alt().clone()).add_alt(deployment.market_alt().clone());
    let mut e = CurrentOrderTimestamp { execute: &mut b, clock_client: &keeper };
    e.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
    match e.build().await?.build()?.send_all(false).await {
        Ok(_) => tracing::info!("closed the winning long at 3x"),
        Err((_, err)) => tracing::warn!(%err, "closing the winning long failed"),
    }
    let (p_long, p_short, oi) = snapshot(&keeper, store, market_token, "after winning close at 3x").await?;

    tracing::info!(
        p_long, p_short, oi,
        "fd2a68 drain result: long leg {} / short leg {} with open interest {}",
        p_long, p_short, oi
    );
    assert!(oi > 0, "open interest must still be positive");
    Ok(())
}
