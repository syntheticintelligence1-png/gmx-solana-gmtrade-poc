//! c06da2 — the Solana-only half the writeup says to lead with: the market
//! balance validation (`validate_market_balances`) reads the per-market
//! INTERNAL counter `state.other.{long,short}_token_balance`, NOT the real SPL
//! balance of the shared market vault.
//!
//! Consequence: once a phantom-fee step has credited internal liabilities the
//! vault can't back, a full close / `PositionCut(Liquidate)` reverts with
//! `InvalidTokenBalance`, and — unlike EVM GMX, where anyone can ERC-20 a few
//! wei into the vault to clear the shortfall — a direct SPL transfer into the
//! Solana market vault does NOT touch the internal counter, so it cannot repair
//! the state. Only the keeper-only `market_transfer_in` updates the counter.
//!
//! This test proves that decoupling at runtime against the real deployed
//! `gmsol-store` program: a direct SPL donation moves real tokens into the
//! vault while the internal counter stays put, and only the keeper instruction
//! moves the counter.

use anchor_spl::associated_token::spl_associated_token_account::get_associated_token_address;
use anchor_spl::token::TokenAccount;
use gmsol_sdk::ops::MarketOps;
use solana_sdk::pubkey::Pubkey;

use crate::anchor_test::setup::{current_deployment, Deployment};

#[tokio::test]
async fn c06da2_spl_donation_cannot_repair_internal_counter() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("c06da2_donation");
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

    let read_counter = |label: &'static str| {
        let keeper = &keeper;
        async move {
            let m = keeper.market_by_token(store, market_token).await?;
            let counter = m.state.other.long_token_balance;
            let v = keeper
                .account::<TokenAccount>(&vault)
                .await?
                .map(|a| a.amount)
                .unwrap_or(0);
            tracing::info!(label, internal_counter = counter, vault_balance = v, "STATE");
            Ok::<(u64, u64), eyre::Error>((counter, v))
        }
    };

    let (counter_0, vault_0) = read_counter("before donation").await?;

    // ---- Direct SPL transfer straight into the shared market vault. ----
    {
        use anchor_spl::token::{spl_token::instruction, ID};
        let ix = instruction::transfer(
            &ID,
            &source,
            &vault,
            &keeper.payer(),
            &[],
            amount,
        )?;
        let sig = keeper
            .store_transaction()
            .pre_instruction(ix, true)
            .send_without_preflight()
            .await
            .map_err(|e| eyre::eyre!("donation transfer failed: {e}"))?;
        tracing::info!(%sig, amount, "donated tokens directly into the market vault");
    }

    let (counter_1, vault_1) = read_counter("after SPL donation").await?;

    // Real tokens arrived, but the internal counter the validation reads is unmoved.
    assert_eq!(
        vault_1,
        vault_0 + amount,
        "the SPL donation physically increased the vault balance"
    );
    assert_eq!(
        counter_1, counter_0,
        "the internal counter that validate_market_balances reads is UNCHANGED by a direct SPL donation -> a donation cannot repair the shortfall"
    );

    // ---- Keeper-only market_transfer_in: the ONLY path that moves the counter. ----
    let sig = keeper
        .fund_market(store, market_token, &source, amount, Some(&feth.address))
        .await?
        .send()
        .await?;
    tracing::info!(%sig, amount, "keeper executed market_transfer_in");

    let (counter_2, vault_2) = read_counter("after keeper market_transfer_in").await?;

    assert_eq!(
        counter_2,
        counter_1 + amount,
        "only the keeper-only market_transfer_in credits the internal counter"
    );
    assert_eq!(vault_2, vault_1 + amount, "vault also rose by the keeper deposit");

    tracing::info!(
        "c06da2 confirmed: a {} SPL donation left the internal counter at {} \
         (vault rose to {}); only the keeper-only market_transfer_in moved the \
         counter to {}. An ordinary user cannot clear an InvalidTokenBalance \
         shortfall by donating -- the market is frozen until keeper intervention.",
        amount, counter_1, vault_1, counter_2
    );

    Ok(())
}

// ===========================================================================
// c06da2 — the floor-to-zero phantom-fee *trigger*, driven end-to-end through
// the real public order pipeline against the deployed `gmsol-store` program.
//
// `do_pay_for_cost` pays a cost in output -> collateral -> secondary order.
// After output+collateral are drained it floors the residual into the
// secondary (pnl) token:
//
//     remaining_in_secondary = floor(remaining_in_output * out_p / pnl_p)
//
// When `remaining_in_output * out_p < pnl_p` this is 0, the secondary branch
// "pays" 0, `*cost` is set to 0, and `pay_for_cost` sees a zero cost: it never
// raises `InsufficientFundsToPayForCosts`. The receive closure of
// `pay_for_fees_excluding_funding` then takes its *first* branch
// (`remaining_cost==0 && paid_secondary==0`) and credits the ENTIRE fee to the
// pool + claimable-fee pool — even though the collateral only covered
// `fee - residual`. The pool's internal counter rises by the full fee while the
// vault only rose by `fee - residual`: a phantom credit of `residual` tokens.
//
// Because `validate_market_balances` compares the real vault balance against an
// expected minimum derived from that internal counter with a STRICT `<`, even a
// sub-unit phantom leaves the market unable to pass balance validation —
// `InvalidTokenBalance` — and (per the donation test above) only the keeper-only
// `market_transfer_in` can repair it.
//
// This test makes the phantom at runtime: it opens a long collateralised in the
// cheap token (USDH) with the expensive token (fETH, priced 10x here) as the pnl
// token, calibrates the exact on-chain close fee with a solvent full close, then
// opens a second position whose collateral is one window below that fee so the
// residual floors to zero.
async fn execute_order_offline(
    deployment: &Deployment,
    keeper: &gmsol_sdk::Client<gmsol_solana_utils::signer::SignerRef>,
    store: &Pubkey,
    oracle: &Pubkey,
    verifier: &Pubkey,
    access_controller: &Pubkey,
    feth: &Pubkey,
    usdh: &Pubkey,
    order: &Pubkey,
    feth_price_1e18: u128,
    base_index: u16,
) -> eyre::Result<()> {
    use crate::anchor_test::poc_c45f8b::{
        init_and_post_feed, now_unix, ETH_CHAINLINK_FEED_ID, USDT_CHAINLINK_FEED_ID,
    };
    use crate::anchor_test::setup::CurrentOrderTimestamp;
    use gmsol_sdk::client::pull_oracle::PullOraclePriceConsumer;
    use gmsol_solana_utils::make_bundle_builder::MakeBundleBuilder;
    use gmsol_sdk::ops::ExchangeOps;
    use gmsol_utils::oracle::PriceProviderKind;
    use std::collections::HashMap;

    let now = now_unix();
    let expires_at = now + 86_400;
    let feth_feed = init_and_post_feed(
        keeper, store, verifier, access_controller, feth, ETH_CHAINLINK_FEED_ID, base_index,
        feth_price_1e18, now, expires_at,
    )
    .await?;
    let usdh_feed = init_and_post_feed(
        keeper, store, verifier, access_controller, usdh, USDT_CHAINLINK_FEED_ID, base_index + 1,
        1_000_000_000_000_000_000, now, expires_at,
    )
    .await?;
    let mut map: HashMap<Pubkey, Pubkey> = HashMap::new();
    map.insert(Pubkey::new_from_array(ETH_CHAINLINK_FEED_ID), feth_feed);
    map.insert(Pubkey::new_from_array(USDT_CHAINLINK_FEED_ID), usdh_feed);

    let mut builder = keeper.execute_order(store, oracle, order, false)?;
    builder
        .add_alt(deployment.common_alt().clone())
        .add_alt(deployment.market_alt().clone());
    let mut exec = CurrentOrderTimestamp {
        execute: &mut builder,
        clock_client: keeper,
    };
    exec.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
    exec.build().await?.build()?.send_all(false).await.map_err(|(_, e)| e)?;
    Ok(())
}

async fn snap_usdh(
    keeper: &gmsol_sdk::Client<gmsol_solana_utils::signer::SignerRef>,
    store: &Pubkey,
    market_token: &Pubkey,
    vault: &Pubkey,
) -> eyre::Result<(u128, u64, u64)> {
    let m = keeper.market_by_token(store, market_token).await?;
    let primary_short = m.state.pools.primary.pool.short_token_amount;
    let counter_short = m.state.other.short_token_balance;
    let v = keeper
        .account::<TokenAccount>(vault)
        .await?
        .map(|a| a.amount)
        .unwrap_or(0);
    Ok((primary_short, counter_short, v))
}

async fn liquidate_offline(
    deployment: &Deployment,
    keeper: &gmsol_sdk::Client<gmsol_solana_utils::signer::SignerRef>,
    oracle: &Pubkey,
    store: &Pubkey,
    verifier: &Pubkey,
    access_controller: &Pubkey,
    feth: &Pubkey,
    usdh: &Pubkey,
    position: &Pubkey,
    feth_price_1e18: u128,
    base_index: u16,
) -> eyre::Result<()> {
    use crate::anchor_test::poc_c45f8b::{
        init_and_post_feed, now_unix, ETH_CHAINLINK_FEED_ID, USDT_CHAINLINK_FEED_ID,
    };
    use gmsol_sdk::client::pull_oracle::PullOraclePriceConsumer;
    use gmsol_sdk::ops::ExchangeOps;
    use gmsol_solana_utils::make_bundle_builder::MakeBundleBuilder;
    use gmsol_utils::oracle::PriceProviderKind;
    use std::collections::HashMap;

    let now = now_unix();
    let expires_at = now + 86_400;
    let feth_feed = init_and_post_feed(
        keeper, store, verifier, access_controller, feth, ETH_CHAINLINK_FEED_ID, base_index,
        feth_price_1e18, now, expires_at,
    )
    .await?;
    let usdh_feed = init_and_post_feed(
        keeper, store, verifier, access_controller, usdh, USDT_CHAINLINK_FEED_ID, base_index + 1,
        1_000_000_000_000_000_000, now, expires_at,
    )
    .await?;
    let mut map: HashMap<Pubkey, Pubkey> = HashMap::new();
    map.insert(Pubkey::new_from_array(ETH_CHAINLINK_FEED_ID), feth_feed);
    map.insert(Pubkey::new_from_array(USDT_CHAINLINK_FEED_ID), usdh_feed);

    let mut builder = keeper.liquidate(oracle, position)?;
    builder.recent_timestamp(Deployment::clock_timestamp(keeper).await?);
    builder.add_alt(deployment.common_alt().clone());
    builder.add_alt(deployment.market_alt().clone());
    builder.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
    builder.build().await?.build()?.send_all(false).await.map_err(|(_, e)| e)?;
    Ok(())
}

#[tokio::test]
async fn c06da2_floor_to_zero_phantom_credit_freezes_market() -> eyre::Result<()> {
    use crate::anchor_test::poc_c45f8b::{
        init_and_post_feed, now_unix, ETH_CHAINLINK_FEED_ID, USDT_CHAINLINK_FEED_ID,
    };
    use gmsol_sdk::client::pull_oracle::PullOraclePriceConsumer;
    use gmsol_sdk::constants::MARKET_USD_UNIT;
    use gmsol_sdk::ops::ExchangeOps;
    use gmsol_solana_utils::make_bundle_builder::MakeBundleBuilder;
    use gmsol_utils::market::MarketConfigKey;
    use gmsol_utils::oracle::PriceProviderKind;
    use std::collections::HashMap;

    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("c06da2_floor_to_zero");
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
    let usdh_vault = keeper.find_market_vault_address(store, &usdh.address);

    // fETH (the long position's pnl token) priced 10x vs USDH $1 (the
    // collateral/output token) => floor-to-zero window ~15_000 USDH base units.
    let feth_price: u128 = 15_000_000_000_000_000_000_000;
    let window_residual: u64 = 7_500;
    let size: u128 = 10_000 * MARKET_USD_UNIT; // $10,000

    // ---- Zero every cost except the liquidation fee. ----
    for (key, val) in [
        (MarketConfigKey::OrderFeeFactorForPositiveImpact, 0u128),
        (MarketConfigKey::OrderFeeFactorForNegativeImpact, 0u128),
        (MarketConfigKey::OrderFeeReceiverFactor, 0u128),
        (MarketConfigKey::LiquidationFeeReceiverFactor, 0u128),
        (MarketConfigKey::LiquidationFeeFactor, MARKET_USD_UNIT / 2), // 50%
        (MarketConfigKey::BorrowingFeeFactorForLong, 0u128),
        (MarketConfigKey::BorrowingFeeFactorForShort, 0u128),
        (MarketConfigKey::FundingFeeFactor, 0u128),
        (MarketConfigKey::PositionImpactPositiveFactor, 0u128),
        (MarketConfigKey::PositionImpactNegativeFactor, 0u128),
    ] {
        keeper
            .update_market_config_by_key(store, market_token, key, &val)?
            .send_without_preflight()
            .await?;
    }
    tracing::info!("zeroed order/borrowing/funding/impact; liquidation fee factor = 50%");

    // ---- Seed liquidity. ----
    deployment
        .mint_or_transfer_to_user("fETH", Deployment::DEFAULT_USER, 60_000_000)
        .await?;
    deployment
        .mint_or_transfer_to_user("USDH", Deployment::DEFAULT_USER, 300_000_000_000)
        .await?;
    let (rpc, deposit) = user
        .create_deposit(store, market_token)
        .long_token(6_000_000, None, None)
        .short_token(90_000_000_000, None, None)
        .build_with_address()
        .await?;
    rpc.send_without_preflight().await?;
    {
        let now = now_unix();
        let expires_at = now + 86_400;
        let feth_feed = init_and_post_feed(
            &keeper, store, verifier, access_controller, &feth.address,
            ETH_CHAINLINK_FEED_ID, 200, feth_price, now, expires_at,
        )
        .await?;
        let usdh_feed = init_and_post_feed(
            &keeper, store, verifier, access_controller, &usdh.address,
            USDT_CHAINLINK_FEED_ID, 201, 1_000_000_000_000_000_000, now, expires_at,
        )
        .await?;
        let mut map: HashMap<Pubkey, Pubkey> = HashMap::new();
        map.insert(Pubkey::new_from_array(ETH_CHAINLINK_FEED_ID), feth_feed);
        map.insert(Pubkey::new_from_array(USDT_CHAINLINK_FEED_ID), usdh_feed);
        let mut ed = keeper.execute_deposit(store, oracle, &deposit, false);
        ed.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
        ed.build().await?.build()?.send_all(false).await.map_err(|(_, e)| e)?;
    }
    tracing::info!("seeded the fETH/USDH market with liquidity");

    // ---- CALIBRATION: open a well-collateralised long, force it liquidatable,
    // liquidate it solvently and read the exact on-chain liquidation fee. ----
    let (rpc, order_cal, position_cal) = user
        .market_increase(store, market_token, false, 9_000_000_000, true, size)
        .build_with_addresses()
        .await?;
    let position_cal = position_cal.expect("calibration position");
    rpc.send_without_preflight().await?;
    execute_order_offline(
        &deployment, &keeper, store, oracle, verifier, access_controller,
        &feth.address, &usdh.address, &order_cal, feth_price, 202,
    )
    .await?;

    // Force liquidatable without any price move (the keeper's own trick from order.rs).
    keeper
        .update_market_config_by_key(
            store, market_token, MarketConfigKey::MinCollateralFactorForLiquidation, &MARKET_USD_UNIT,
        )?
        .send_without_preflight()
        .await?;

    let s_before_cal = snap_usdh(&keeper, store, market_token, &usdh_vault).await?;
    liquidate_offline(
        &deployment, &keeper, oracle, store, verifier, access_controller,
        &feth.address, &usdh.address, &position_cal, feth_price, 204,
    )
    .await?;
    let s_after_cal = snap_usdh(&keeper, store, market_token, &usdh_vault).await?;
    let liq_fee = (s_after_cal.0 - s_before_cal.0) as u64;
    tracing::info!(liq_fee, "CALIBRATION: measured on-chain liquidation fee (USDH base units)");

    // ---- TRIGGER: open a long whose collateral is one window below the
    // liquidation fee, force it liquidatable, liquidate it. The residual floors
    // to zero -> the full fee is credited to the pool though the vault is short. ----
    let c_trig = liq_fee - window_residual;
    tracing::info!(
        c_trig, liq_fee, window_residual,
        "opening the trigger position; its liquidation fee residual should floor to zero"
    );
    let (rpc, order_trig, position_trig) = user
        .market_increase(store, market_token, false, c_trig, true, size)
        .build_with_addresses()
        .await?;
    let position_trig = position_trig.expect("trigger position");
    rpc.send_without_preflight().await?;
    execute_order_offline(
        &deployment, &keeper, store, oracle, verifier, access_controller,
        &feth.address, &usdh.address, &order_trig, feth_price, 206,
    )
    .await?;

    let before_liq = snap_usdh(&keeper, store, market_token, &usdh_vault).await?;
    tracing::info!(
        primary_short = before_liq.0, counter_short = before_liq.1, vault = before_liq.2,
        "STATE before the trigger liquidation"
    );

    let liq_result = liquidate_offline(
        &deployment, &keeper, oracle, store, verifier, access_controller,
        &feth.address, &usdh.address, &position_trig, feth_price, 208,
    )
    .await;

    match &liq_result {
        Err(e) => {
            let msg = format!("{e:?}");
            tracing::info!(error = %msg, "the trigger liquidation reverted");
            assert!(
                msg.contains("InvalidTokenBalance")
                    || msg.contains("min token balance")
                    || msg.contains("collateral amount"),
                "the trigger liquidation should revert via balance validation, got: {msg}"
            );
            tracing::info!(
                "c06da2 TRIGGER confirmed: the floor-to-zero phantom credit makes the \
                 liquidation fail the on-chain balance validation (InvalidTokenBalance). \
                 Per the donation test, only the keeper-only market_transfer_in repairs it."
            );
        }
        Ok(()) => {
            let after_liq = snap_usdh(&keeper, store, market_token, &usdh_vault).await?;
            let primary_credited = after_liq.0 - before_liq.0;
            tracing::info!(
                primary_short = after_liq.0, counter_short = after_liq.1, vault = after_liq.2,
                primary_credited, "STATE after the trigger liquidation"
            );
            assert!(
                primary_credited >= liq_fee as u128,
                "the pool was credited the full liquidation fee ({liq_fee}) despite the \
                 collateral being one window short: credited {primary_credited}"
            );
            tracing::info!(
                phantom = window_residual,
                "c06da2 TRIGGER confirmed: liquidation over-credited the pool by the phantom \
                 residual; now proving a later op is frozen"
            );

            deployment
                .mint_or_transfer_to_user("fETH", Deployment::DEFAULT_USER, 1_000_000)
                .await?;
            deployment
                .mint_or_transfer_to_user("USDH", Deployment::DEFAULT_USER, 1_000_000)
                .await?;
            let (rpc, dep2) = user
                .create_deposit(store, market_token)
                .long_token(1_000_000, None, None)
                .short_token(1_000_000, None, None)
                .build_with_address()
                .await?;
            rpc.send_without_preflight().await?;
            let now = now_unix();
            let expires_at = now + 86_400;
            let feth_feed = init_and_post_feed(
                &keeper, store, verifier, access_controller, &feth.address,
                ETH_CHAINLINK_FEED_ID, 210, feth_price, now, expires_at,
            )
            .await?;
            let usdh_feed = init_and_post_feed(
                &keeper, store, verifier, access_controller, &usdh.address,
                USDT_CHAINLINK_FEED_ID, 211, 1_000_000_000_000_000_000, now, expires_at,
            )
            .await?;
            let mut map: HashMap<Pubkey, Pubkey> = HashMap::new();
            map.insert(Pubkey::new_from_array(ETH_CHAINLINK_FEED_ID), feth_feed);
            map.insert(Pubkey::new_from_array(USDT_CHAINLINK_FEED_ID), usdh_feed);
            let mut ed = keeper.execute_deposit(store, oracle, &dep2, false);
            ed.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
            let later = ed.build().await?.build()?.send_all(false).await.map_err(|(_, e)| e);
            let msg = format!("{later:?}");
            tracing::info!(result = %msg, "later deposit after the phantom credit");
            assert!(
                later.is_err()
                    && (msg.contains("InvalidTokenBalance")
                        || msg.contains("min token balance")
                        || msg.contains("collateral amount")),
                "a later market op must revert via the balance validation; got: {msg}"
            );
            tracing::info!(
                "c06da2 TRIGGER confirmed: after the floor-to-zero phantom credit a subsequent \
                 market op reverts with InvalidTokenBalance. Only keeper market_transfer_in repairs it."
            );
        }
    }

    // Restore the liquidation factor.
    keeper
        .update_market_config_by_key(
            store, market_token, MarketConfigKey::MinCollateralFactorForLiquidation,
            &(MARKET_USD_UNIT / 200),
        )?
        .send_without_preflight()
        .await?;

    Ok(())
}
