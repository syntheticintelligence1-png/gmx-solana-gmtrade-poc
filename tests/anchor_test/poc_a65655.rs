//! a65655 — the keeper's close/reopen instruction (`update_closed_state`) sets
//! the market's Closed flag with NO borrowing checkpoint first.
//!
//! Confirmed in source: `set_closed` writes only `closed_state_updated_at` and
//! the `Closed` flag; it never advances the borrowing clock
//! (`state.clocks.borrowing`) or accrues the cumulative borrowing factor
//! (`state.pools.borrowing_factor`) at the rate in force before the switch.
//!
//! This test triages that fact on-chain against the real deployed
//! `gmsol-store` program: with a live position (positive open interest and
//! therefore live borrowing), the keeper runs the actual `update_closed_state`
//! instruction, and the borrowing clock + cumulative borrowing factor are
//! unchanged by it — proving the close/reopen path checkpoints nothing, which
//! is what lets weekend borrowing revenue be erased / retroactively mischarged
//! when the rate differs across the open<->closed switch.

use std::collections::HashMap;

use gmsol_programs::anchor_lang;
use gmsol_sdk::client::pull_oracle::PullOraclePriceConsumer;
use gmsol_sdk::ops::{ExchangeOps, MarketOps};
use gmsol_solana_utils::make_bundle_builder::MakeBundleBuilder;
use gmsol_utils::oracle::PriceProviderKind;
use solana_sdk::pubkey::Pubkey;

use crate::anchor_test::poc_c45f8b::{
    init_and_post_feed, now_unix, ETH_CHAINLINK_FEED_ID, USDT_CHAINLINK_FEED_ID,
};
use crate::anchor_test::setup::{current_deployment, CurrentOrderTimestamp, Deployment};

#[tokio::test]
async fn a65655_update_closed_state_does_not_checkpoint_borrowing() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("a65655");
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
    let feth = deployment.token("fETH").expect("fETH");
    let usdh = deployment.token("USDH").expect("USDH");

    deployment
        .mint_or_transfer_to_user("fETH", Deployment::DEFAULT_USER, 60_000_000)
        .await?;
    deployment
        .mint_or_transfer_to_user("USDH", Deployment::DEFAULT_USER, 20_000_000_000)
        .await?;

    let post_pair = |base_index: u16| {
        let keeper = &keeper;
        async move {
            let now = now_unix();
            let expires_at = now + 86_400;
            let feth_feed = init_and_post_feed(
                keeper, store, verifier, access_controller, &feth.address,
                ETH_CHAINLINK_FEED_ID, base_index, 1_500_000_000_000_000_000_000, now, expires_at,
            ).await?;
            let usdh_feed = init_and_post_feed(
                keeper, store, verifier, access_controller, &usdh.address,
                USDT_CHAINLINK_FEED_ID, base_index + 1, 1_000_000_000_000_000_000, now, expires_at,
            ).await?;
            let mut map: HashMap<Pubkey, Pubkey> = HashMap::new();
            map.insert(Pubkey::new_from_array(ETH_CHAINLINK_FEED_ID), feth_feed);
            map.insert(Pubkey::new_from_array(USDT_CHAINLINK_FEED_ID), usdh_feed);
            Ok::<HashMap<Pubkey, Pubkey>, eyre::Error>(map)
        }
    };

    // ---- Seed liquidity and open a long so borrowing is live. ----
    let (rpc, deposit) = user
        .create_deposit(store, market_token)
        .long_token(6_000_000, None, None)
        .short_token(9_000_000_000, None, None)
        .build_with_address()
        .await?;
    rpc.send_without_preflight().await?;
    let map = post_pair(160).await?;
    let mut ed = keeper.execute_deposit(store, oracle, &deposit, false);
    ed.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
    ed.build().await?.build()?.send_all(false).await.map_err(|(_, e)| e)?;

    let (rpc, order) = user
        .market_increase(store, market_token, false, 200_000_000, true, 100_000_000_000_000_000_000_000)
        .build_with_address()
        .await?;
    rpc.send_without_preflight().await?;
    let map = post_pair(162).await?;
    let mut b = keeper.execute_order(store, oracle, &order, false)?;
    b.add_alt(deployment.common_alt().clone()).add_alt(deployment.market_alt().clone());
    let mut e = CurrentOrderTimestamp { execute: &mut b, clock_client: &keeper };
    e.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
    e.build().await?.build()?.send_all(false).await.map_err(|(_, err)| err)?;
    tracing::info!("opened a long: borrowing is now live on the market");

    let before = keeper.market_by_token(store, market_token).await?;
    let clock_borrow_before = before.state.clocks.borrowing;
    let bf_long_before = before.state.pools.borrowing_factor.pool.long_token_amount;
    let bf_short_before = before.state.pools.borrowing_factor.pool.short_token_amount;
    let tb_long_before = before.state.pools.total_borrowing.pool.long_token_amount;
    let tb_short_before = before.state.pools.total_borrowing.pool.short_token_amount;
    tracing::info!(
        clock_borrow_before, bf_long_before, bf_short_before, tb_long_before, tb_short_before,
        "BORROWING STATE before update_closed_state"
    );

    // Let wall-clock time pass so a checkpoint, if it existed, would move.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;

    // ---- Keeper runs the real close/reopen instruction. ----
    let map = post_pair(164).await?;
    let mut ucs = keeper.update_closed_state(store, oracle, market_token);
    ucs.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
    ucs.build().await?.build()?.send_all(false).await.map_err(|(_, err)| err)?;
    tracing::info!("keeper executed update_closed_state");

    let after = keeper.market_by_token(store, market_token).await?;
    let clock_borrow_after = after.state.clocks.borrowing;
    let bf_long_after = after.state.pools.borrowing_factor.pool.long_token_amount;
    let bf_short_after = after.state.pools.borrowing_factor.pool.short_token_amount;
    let tb_long_after = after.state.pools.total_borrowing.pool.long_token_amount;
    let tb_short_after = after.state.pools.total_borrowing.pool.short_token_amount;
    tracing::info!(
        clock_borrow_after, bf_long_after, bf_short_after, tb_long_after, tb_short_after,
        "BORROWING STATE after update_closed_state"
    );

    assert_eq!(
        clock_borrow_after, clock_borrow_before,
        "update_closed_state did NOT advance the borrowing clock (no checkpoint)"
    );
    assert_eq!(
        bf_long_after, bf_long_before,
        "update_closed_state did NOT accrue the cumulative long borrowing factor (no checkpoint)"
    );
    assert_eq!(
        bf_short_after, bf_short_before,
        "update_closed_state did NOT accrue the cumulative short borrowing factor (no checkpoint)"
    );

    tracing::info!(
        "a65655 confirmed: the keeper's close/reopen instruction advanced \
         closed_state only; the borrowing clock stayed at {} and the cumulative \
         borrowing factor stayed at long={} short={}. No borrowing checkpoint is \
         taken across the open<->closed switch.",
        clock_borrow_after, bf_long_after, bf_short_after
    );

    Ok(())
}

// ---------------------------------------------------------------------------
// Full weekend cycle on a market whose index token can close while both
// collaterals stay open (fETH index, USDH long+short, all Chainlink).
//
// Because `update_closed_state` flips the Closed flag WITHOUT checkpointing
// borrowing, the rate in force at the *next* checkpoint is applied retroactively
// to the whole un-checkpointed window. That is wrong in both directions:
//
//   * checkpoint taken while closed  -> open-market seconds billed at the
//     closed rate (0)        => accrued borrowing revenue ERASED.
//   * checkpoint taken after reopen  -> closed seconds billed at the open
//     rate                   => positions retroactively OVERCHARGED.
// ---------------------------------------------------------------------------

mod weekend {
    use std::collections::HashMap;

    use gmsol_chainlink_datastreams::chainlink_data_streams_report::{
        feed_id::ID as ReportId, report::v8::ReportDataV8,
    };
    use gmsol_sdk::client::ops::OracleOps;
    use gmsol_sdk::client::pull_oracle::PullOraclePriceConsumer;
    use gmsol_sdk::ops::token_config::{TokenConfigOps, UpdateFeedConfig};
    use gmsol_sdk::ops::{ExchangeOps, MarketOps};
    use gmsol_sdk::serde::StringPubkey;
    use gmsol_sdk::Client;
    use gmsol_solana_utils::make_bundle_builder::MakeBundleBuilder;
    use gmsol_solana_utils::signer::SignerRef;
    use gmsol_utils::market::{MarketConfigFlag, MarketConfigKey};
    use gmsol_utils::oracle::PriceProviderKind;
    use num_bigint::BigInt;
    use solana_sdk::pubkey::Pubkey;

    use crate::anchor_test::poc_c45f8b::{
        init_and_post_feed, now_unix, ETH_CHAINLINK_FEED_ID, USDT_CHAINLINK_FEED_ID,
    };
    use crate::anchor_test::setup::{current_deployment, CurrentOrderTimestamp, Deployment};

    /// Same ETH stream, schema v8: the first two bytes of a Data Streams feed id
    /// are the schema version, and v8 is the first schema carrying `marketStatus`.
    const ETH_V8_FEED_ID: [u8; 32] = {
        let mut id = ETH_CHAINLINK_FEED_ID;
        id[0] = 0x00;
        id[1] = 0x08;
        id
    };
    const STATUS_CLOSED: u32 = 1;
    const STATUS_OPEN: u32 = 2;
    const FETH_PRICE: u128 = 1_500_000_000_000_000_000_000;
    const USDH_PRICE: u128 = 1_000_000_000_000_000_000;

    fn craft_full_report_v8(
        feed_id: [u8; 32],
        price_1e18: u128,
        ts: u32,
        expires_at: u32,
        status: u32,
    ) -> Vec<u8> {
        let data = ReportDataV8 {
            feed_id: ReportId(feed_id),
            valid_from_timestamp: ts,
            observations_timestamp: ts,
            native_fee: BigInt::from(0u8),
            link_fee: BigInt::from(0u8),
            expires_at,
            // v8 carries this one in nanoseconds.
            last_update_timestamp: u64::from(ts) * 1_000_000_000,
            mid_price: BigInt::from(price_1e18),
            market_status: status,
        };
        let blob = data.abi_encode().expect("abi encode v8 report");
        let mut payload = Vec::with_capacity(96 + 64 + blob.len());
        payload.extend_from_slice(&[0u8; 96]);
        let mut offset = [0u8; 32];
        offset[24..32].copy_from_slice(&128u64.to_be_bytes());
        payload.extend_from_slice(&offset);
        let mut length = [0u8; 32];
        length[24..32].copy_from_slice(&(blob.len() as u64).to_be_bytes());
        payload.extend_from_slice(&length);
        payload.extend_from_slice(&blob);
        payload
    }

    struct Ctx<'a> {
        deployment: &'a Deployment,
        keeper: &'a Client<SignerRef>,
        store: &'a Pubkey,
        oracle: &'a Pubkey,
        market_token: &'a Pubkey,
        feth: Pubkey,
        usdh: Pubkey,
    }

    /// (borrowing clock, cumulative long borrowing factor, closed flag, closed_state_updated_at)
    type Snap = (i64, u128, bool, i64);

    impl Ctx<'_> {
        /// Post fETH (v3 when `v8_status` is None, else v8 with that status) and USDH (v3).
        async fn post(
            &self,
            index: u16,
            v8_status: Option<u32>,
        ) -> eyre::Result<HashMap<Pubkey, Pubkey>> {
            let d = self.deployment;
            let now = now_unix();
            let exp = now + 86_400;
            let mut map = HashMap::new();
            match v8_status {
                None => {
                    let f = init_and_post_feed(
                        self.keeper,
                        self.store,
                        &d.chainlink_verifier_program,
                        &d.chainlink_access_controller,
                        &self.feth,
                        ETH_CHAINLINK_FEED_ID,
                        index,
                        FETH_PRICE,
                        now,
                        exp,
                    )
                    .await?;
                    map.insert(Pubkey::new_from_array(ETH_CHAINLINK_FEED_ID), f);
                }
                Some(status) => {
                    let feed_id = Pubkey::new_from_array(ETH_V8_FEED_ID);
                    let (rpc, feed) = self.keeper.initialize_price_feed(
                        self.store,
                        index,
                        PriceProviderKind::ChainlinkDataStreams,
                        &self.feth,
                        &feed_id,
                    );
                    rpc.send().await?;
                    let report = craft_full_report_v8(ETH_V8_FEED_ID, FETH_PRICE, now, exp, status);
                    let sig = self
                        .keeper
                        .update_price_feed_with_chainlink(
                            self.store,
                            &feed,
                            &d.chainlink_verifier_program,
                            &d.chainlink_access_controller,
                            &report,
                        )?
                        .send_without_preflight()
                        .await?;
                    tracing::info!(%sig, market_status = status, "posted real v8 fETH report");
                    map.insert(feed_id, feed);
                }
            }
            let u = init_and_post_feed(
                self.keeper,
                self.store,
                &d.chainlink_verifier_program,
                &d.chainlink_access_controller,
                &self.usdh,
                USDT_CHAINLINK_FEED_ID,
                index + 1,
                USDH_PRICE,
                now,
                exp,
            )
            .await?;
            map.insert(Pubkey::new_from_array(USDT_CHAINLINK_FEED_ID), u);
            Ok(map)
        }

        /// The borrowing checkpoint instruction.
        async fn update_fees(&self, map: HashMap<Pubkey, Pubkey>) -> eyre::Result<()> {
            let mut b = self
                .keeper
                .update_fees_state(self.store, self.oracle, self.market_token);
            b.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
            let sigs = b
                .build()
                .await?
                .build()?
                .send_all(false)
                .await
                .map_err(|(_, e)| e)?;
            tracing::info!(?sigs, "update_fees_state (borrowing checkpoint) executed");
            Ok(())
        }

        async fn update_closed(&self, map: HashMap<Pubkey, Pubkey>) -> eyre::Result<()> {
            let mut b = self
                .keeper
                .update_closed_state(self.store, self.oracle, self.market_token);
            b.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
            let sigs = b
                .build()
                .await?
                .build()?
                .send_all(false)
                .await
                .map_err(|(_, e)| e)?;
            tracing::info!(?sigs, "update_closed_state executed");
            Ok(())
        }

        async fn snap(&self, label: &str) -> eyre::Result<Snap> {
            let m = self
                .keeper
                .market_by_token(self.store, self.market_token)
                .await?;
            let clock = m.state.clocks.borrowing;
            let bf = m.state.pools.borrowing_factor.pool.long_token_amount;
            let closed = (m.flags.value >> 5) & 1 == 1;
            let closed_at = m.closed_state_updated_at;
            tracing::info!(
                label,
                borrowing_clock = clock,
                cum_borrowing_factor_long = bf,
                closed,
                closed_state_updated_at = closed_at,
                "SNAPSHOT"
            );
            Ok((clock, bf, closed, closed_at))
        }
    }

    #[tokio::test]
    async fn a65655_weekend_close_reopen_erases_and_overcharges_borrowing() -> eyre::Result<()> {
        let deployment = current_deployment().await?;
        let _guard = deployment.use_accounts().await?;
        let span = tracing::info_span!("a65655_weekend");
        let _enter = span.enter();

        let user = deployment.user_client(Deployment::DEFAULT_USER)?;
        let keeper = deployment.user_client(Deployment::DEFAULT_KEEPER)?;
        let store = &deployment.store;
        let oracle = &deployment.oracle();
        // Index token (fETH) is NOT a collateral token here, so it can close
        // while both collaterals (USDH) stay open -- the real weekend shape.
        let market_token = deployment
            .market_token("fETH", "USDH", "USDH")
            .expect("fETH/USDH/USDH market");
        let feth = deployment.token("fETH").expect("fETH").address;
        let usdh = deployment.token("USDH").expect("USDH").address;
        let ctx = Ctx {
            deployment: &deployment,
            keeper: &keeper,
            store,
            oracle,
            market_token,
            feth,
            usdh,
        };
        let mut idx = (now_unix() % 20_000) as u16;
        let mut next_idx = || {
            idx += 2;
            idx
        };

        // ---- Config: borrowing is free while the market is closed (the realistic
        //      weekend setting), and charged at a visible rate while open. ----
        let base_open: u128 = 1_000_000_000_000_000;
        for (key, v) in [
            (MarketConfigKey::BorrowingFeeBaseFactorForLong, base_open),
            (
                MarketConfigKey::BorrowingFeeAboveOptimalUsageFactorForLong,
                base_open,
            ),
            (MarketConfigKey::MarketClosedBorrowingFeeBaseFactor, 0u128),
            (
                MarketConfigKey::MarketClosedBorrowingFeeAboveOptimalUsageFactor,
                0u128,
            ),
        ] {
            keeper
                .update_market_config_by_key(store, market_token, key, &v)?
                .send()
                .await?;
        }
        keeper
            .update_market_config_flag_by_key(
                store,
                market_token,
                MarketConfigFlag::EnableMarketClosedParams,
                true,
            )?
            .send()
            .await?;
        tracing::info!(
            open_base_factor = base_open,
            closed_base_factor = 0,
            "market configured: borrowing free while closed, charged while open"
        );

        // ---- Liquidity (USDH on both sides) and a long position, so long-side
        //      borrowing is actually live. ----
        deployment
            .mint_or_transfer_to_user("USDH", Deployment::DEFAULT_USER, 60_000_000_000)
            .await?;
        let (rpc, deposit) = user
            .create_deposit(store, market_token)
            .long_token(9_000_000_000, None, None)
            .short_token(9_000_000_000, None, None)
            .build_with_address()
            .await?;
        rpc.send_without_preflight().await?;
        let map = ctx.post(next_idx(), None).await?;
        let mut ed = keeper.execute_deposit(store, oracle, &deposit, false);
        ed.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
        ed.build()
            .await?
            .build()?
            .send_all(false)
            .await
            .map_err(|(_, e)| e)?;
        tracing::info!("liquidity deposited");

        let (rpc, order) = user
            .market_increase(
                store,
                market_token,
                false,
                1_000_000_000,
                true,
                400_000_000_000_000_000_000_000,
            )
            .build_with_address()
            .await?;
        rpc.send_without_preflight().await?;
        let map = ctx.post(next_idx(), None).await?;
        let mut b = keeper.execute_order(store, oracle, &order, false)?;
        b.add_alt(deployment.common_alt().clone())
            .add_alt(deployment.market_alt().clone());
        let mut e = CurrentOrderTimestamp {
            execute: &mut b,
            clock_client: &keeper,
        };
        e.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
        e.build()
            .await?
            .build()?
            .send_all(false)
            .await
            .map_err(|(_, err)| err)?;
        tracing::info!("long position opened -- long-side borrowing is live");

        // ================= Phase A: market OPEN, measure the honest rate ============
        ctx.update_fees(ctx.post(next_idx(), None).await?).await?;
        let (t0, f0, c0, _) = ctx.snap("A0 open, checkpointed").await?;
        assert!(!c0, "market starts open");
        tokio::time::sleep(std::time::Duration::from_secs(8)).await;
        ctx.update_fees(ctx.post(next_idx(), None).await?).await?;
        let (t1, f1, _, _) = ctx.snap("A1 open, checkpointed").await?;
        let open_secs = (t1 - t0) as u128;
        assert!(open_secs > 0 && f1 > f0, "borrowing must accrue while open");
        let r_open = (f1 - f0) / open_secs;
        tracing::info!(
            open_secs,
            delta = f1 - f0,
            r_open,
            "measured OPEN-market borrowing rate (cumulative factor per second)"
        );

        // Switch fETH to its v8 stream, which is the schema that carries marketStatus.
        keeper
            .update_feed_config(
                store,
                &deployment.token_map(),
                &feth,
                PriceProviderKind::ChainlinkDataStreams,
                UpdateFeedConfig::builder()
                    .feed_id(Some(StringPubkey(Pubkey::new_from_array(ETH_V8_FEED_ID))))
                    .build(),
            )?
            .send()
            .await?;
        tracing::info!("fETH ChainlinkDataStreams feed -> v8 stream (carries marketStatus)");

        // Let real, chargeable open-market borrowing accrue WITHOUT a checkpoint.
        tokio::time::sleep(std::time::Duration::from_secs(8)).await;

        // ================= Phase B: Friday close ====================================
        ctx.update_closed(ctx.post(next_idx(), Some(STATUS_CLOSED)).await?)
            .await?;
        let (tb0, fb0, cb0, closed_at) = ctx.snap("B0 after close").await?;
        assert!(cb0, "oracle reported Closed -> market must be closed");
        assert_eq!(tb0, t1, "close did NOT checkpoint the borrowing clock");
        assert_eq!(
            fb0, f1,
            "close did NOT checkpoint the cumulative borrowing factor"
        );
        let unbilled_open_secs = (closed_at - t1) as u128;
        tracing::info!(
            closed_at,
            unbilled_open_secs,
            "market CLOSED with {} open-market seconds still un-checkpointed",
            unbilled_open_secs
        );

        // ---- IMPACT 1: the next checkpoint happens while closed, so those
        //      open-market seconds are billed at the CLOSED rate (0) -> erased. ----
        ctx.update_fees(ctx.post(next_idx(), Some(STATUS_CLOSED)).await?)
            .await?;
        let (tb1, fb1, _, _) = ctx.snap("B1 checkpoint taken while closed").await?;
        assert!(tb1 > t1, "clock advanced past the open-market seconds");
        let erased = r_open * unbilled_open_secs;
        tracing::info!(
            clock_advanced_by = tb1 - t1,
            charged = fb1 - f1,
            would_have_been_charged = erased,
            "IMPACT 1 (revenue ERASED): open-market seconds billed at the closed rate"
        );
        assert_eq!(
            fb1, f1,
            "ERASED: {} open-market seconds advanced the clock but charged nothing",
            unbilled_open_secs
        );
        assert!(erased > 0, "the erased amount must be non-zero");

        // ================= The weekend ==============================================
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;

        // ================= Phase C: Monday reopen ===================================
        ctx.update_closed(ctx.post(next_idx(), Some(STATUS_OPEN)).await?)
            .await?;
        let (tc0, fc0, cc0, reopened_at) = ctx.snap("C0 after reopen").await?;
        assert!(!cc0, "oracle reported Open -> market must be open again");
        assert_eq!(tc0, tb1, "reopen did NOT checkpoint the borrowing clock");
        assert_eq!(
            fc0, fb1,
            "reopen did NOT checkpoint the cumulative borrowing factor"
        );
        let closed_secs = (reopened_at - tb1) as u128;
        tracing::info!(
            reopened_at,
            closed_secs,
            "market REOPENED after {} closed seconds, still un-checkpointed",
            closed_secs
        );

        // ---- IMPACT 2: the next checkpoint happens while open, so the closed
        //      seconds are billed at the OPEN rate -> retroactive overcharge. ----
        ctx.update_fees(ctx.post(next_idx(), Some(STATUS_OPEN)).await?)
            .await?;
        let (t2, f2, _, _) = ctx.snap("C1 first checkpoint after reopen").await?;
        let elapsed = (t2 - tb1) as u128;
        let charged = f2 - fb1;
        let correct = r_open * elapsed.saturating_sub(closed_secs); // closed rate is 0
        let overcharge = charged.saturating_sub(correct);
        tracing::info!(
            elapsed,
            closed_secs,
            charged,
            correct,
            overcharge,
            r_open,
            "IMPACT 2 (retroactive OVERCHARGE): whole window billed at the open rate"
        );
        assert!(
            charged >= r_open * elapsed * 99 / 100,
            "entire window billed at the open rate"
        );
        assert!(
            overcharge >= r_open * closed_secs * 99 / 100,
            "closed seconds (configured rate 0) billed at the open rate"
        );

        tracing::info!(
            "a65655 CONFIRMED end-to-end against the real deployed program. \
             update_closed_state flipped Closed true->false via genuine v8 Chainlink \
             market-status reports and took NO borrowing checkpoint at either transition. \
             Consequence 1: {} open-market seconds were erased ({} of cumulative borrowing \
             factor never charged). Consequence 2: {} closed seconds (configured rate 0) were \
             retroactively billed at the open rate {}/s, overcharging positions by {} \
             ({:.1}% of that window's charge).",
            unbilled_open_secs,
            erased,
            closed_secs,
            r_open,
            overcharge,
            overcharge as f64 * 100.0 / charged as f64
        );

        // Restore the v3 feed id so the shared deployment is left as found.
        keeper
            .update_feed_config(
                store,
                &deployment.token_map(),
                &feth,
                PriceProviderKind::ChainlinkDataStreams,
                UpdateFeedConfig::builder()
                    .feed_id(Some(StringPubkey(Pubkey::new_from_array(
                        ETH_CHAINLINK_FEED_ID,
                    ))))
                    .build(),
            )?
            .send()
            .await?;
        Ok(())
    }
}
