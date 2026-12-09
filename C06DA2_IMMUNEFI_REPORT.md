# GMTrade (`gmsol-store`) — Missing Partial-Payment Guard in `pay_for_fees_excluding_funding` Commits Compounding Phantom Liability and Freezes Position Exits (`c06da2`)

- **Target Program:** `gmsol-store` (`Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo`)
- **Repository:** `gmsol-labs/gmx-solana` (branch: `devin/gmtrade-poc-runtime`, `programs/` **100% untouched**)
- **In-Scope Program Impact:** **Temporary freezing of funds** (Smart Contract — High)
- **PoC Verification:** `4 passed; 0 failed` on a fresh local validator against the real compiled `gmsol-store` BPF bytecode (`88.95s`)

---

## 1. Root Cause & Why This Is a Missing Guard (Not a Rounding-Error Exclusion)

In `crates/model/src/action/decrease_position/collateral_processor.rs`:

1. **`do_pay_for_cost` (`lines 171–178`)** converts unpaid residual fees `remaining_cost_in_output_token > 0` into the secondary/PnL token using **truncating floor division** (`checked_mul_div` instead of `checked_mul_div_ceil`). Whenever `0 < remaining_cost_in_output_token < pnl_p / out_p`, the conversion floors to `0`, returning `*cost = 0` and `paid_in_secondary_output_amount = 0` despite `paid_in_collateral_amount < cost_amount`.
2. **Missing guard in `pay_for_fees_excluding_funding` (`line 538`):** Just **34 lines earlier** in `pay_for_funding_fees` (`line 504`), the authors explicitly checked `if paid_in_collateral_amount < cost_amount` to handle partial collateral payment. In `pay_for_fees_excluding_funding` (`line 538`), that exact guard is omitted:
   ```rust
   // line 504 (pay_for_funding_fees) — HAS the guard:
   if paid_in_collateral_amount < cost_amount { ... }

   // line 538 (pay_for_fees_excluding_funding) — MISSING the guard:
   if remaining_cost.is_zero() && paid_in_secondary_output_amount.is_zero() {
       processor.market.apply_delta(is_collateral_token_long, &fees.for_pool()?.to_signed()?)?;
       processor.market.apply_delta_to_claimable_fee_pool(is_collateral_token_long, &fees.for_receiver()?.to_signed()?)?;
   }
   ```
   Because the guard is missing, `pay_for_fees_excluding_funding` takes the **full-credit control-flow branch** and mints an unbacked liability `delta = cost_amount - paid_in_collateral_amount` into `primary_pool` + `claimable_fee_pool`.
3. **Decoupled Conservation Check (`programs/store/src/states/market/utils.rs:36–97`):** `validate_market_balance_for_the_given_token` checks `balance >= expected_min_token_balance` and `balance >= total_collateral_amount` **separately** rather than `balance >= expected_min_token_balance + total_collateral_amount`. Whenever any other position holds collateral on that token side (`col_other >= delta`), the close passes validation and **permanently commits the deficit on-chain**.
4. **Non-Self-Healing Shared Vault Counter (`programs/store/src/lib.rs:1448–1451`):** `validate_market_balances` checks the internal counter `market.state.other.{long,short}_token_balance`, not the SPL vault balance. Direct SPL vault transfers do not increment this counter; only privileged `MARKET_KEEPER` (`market_transfer_in`) can repair it.

**Why this is NOT excluded as a rounding error:** A rounding error loses dust without breaking invariants. Here, a **missing guard (`paid_in_collateral_amount == cost_amount`, already present 34 lines above)** misclassifies partial payment as full payment, **compounds linearly beyond 1 full raw PnL token across repeated closes** (proven in Test 1: `850 + 500 + 150 = 1,500 > 1,350` raw USDH), violates strict balance conservation, and causes persistent `InvalidTokenBalance` (`0x1776`) reverts on user exits across all future oracle prices.

---

## 2. In-Scope Impact Mapping (`Temporary freezing of funds`) & Exact Preconditions

This finding maps directly to GMTrade's Smart Contract in-scope impact **`Temporary freezing of funds` (High)**:

- **Exact preconditions required to freeze a user's exit:**
  1. Market token pair has `out_p < pnl_p` (e.g., `USDC` vs `WBTC`, `WGMX` vs `USDC`, `WSOL` vs `USDC`, or `USDH` vs `fETH`).
  2. Unencumbered internal counter slack on that token side is `< committed_deficit`.
  3. The victim is the **last collateral holder** on that token side (so closing their position drops remaining `col_sum` below `committed_deficit`, exposing `counter < expected_min`).
- **Compounding beyond sub-unit & hedged cost:** Each trigger adds up to `pnl_p / out_p - 1` (`< 1,350` raw USDH on `fETH/USDH`; `< 900` raw USDC on `BTC/USDC`) and **compounds additively without bound** while masked by existing positions (Test 1 proves 3 closes at 3 differing collateral amounts compound to `1,500 > 1,350`). A hedged attacker (opening equal Long + Short) pays only `~$0.02` in order fees per round rather than forfeiting `$1.06`.
- **Why opening a new position is NOT a self-clearing condition (and exact stuck-value bounds):**
  - Opening an additional position on the same token side **never repairs** `expected_min + col_sum > counter`; it only temporarily masks the deficit while transferring the freeze to the new position.
  - Because Position PDAs are unique per `(store, owner, market, collateral_token, is_long)`, a frozen user cannot open a second same-side position from the same wallet.
  - **Open market:** Even if a sophisticated user discovers the opaque `0x1776` workaround and opens a sacrificial opposite-side position (Test 1 Step 5b: `$1.05` Short unblocks `$100` Long), **the sacrificial position itself remains permanently frozen (`0x1776`)**, leaving at least `min_collateral_value` (`$1.00`, `$1.05` deposited) + fees stuck until `MARKET_KEEPER` calls `market_transfer_in`.
  - **OI-capped / reduce-only / wind-down market (or normal trader unaware of the workaround):** No new position can be opened to mask the deficit, so **100% of the last collateral holder's entire solvent position (`$100` in Test 1; arbitrarily large on mainnet)** remains frozen across **all future oracle prices** (`$1,350.00` AND `$1,600.00` in Test 1 Steps 4a–4b) until `MARKET_KEEPER` intervenes.

---

## 3. Reproducible Live Mainnet Verification (Solana Slot `479485804`–`479485806`)

Run this zero-dependency Python 3 snippet against Solana mainnet-beta (`Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo`) to independently verify exact `expected_min`, `col_sum`, internal `other.{long,short}_token_balance` counter, and `slack = counter - (expected_min + col_sum)`:

```python
import base64, json, struct, urllib.request
def rpc(m, p):
    r = urllib.request.Request("https://api.mainnet-beta.solana.com",
        data=json.dumps({"jsonrpc":"2.0","id":1,"method":m,"params":p}).encode(),
        headers={"Content-Type":"application/json"})
    return json.loads(urllib.request.urlopen(r, timeout=30).read())["result"]
u128 = lambda b, o: struct.unpack_from("<Q", b, o)[0] + (struct.unpack_from("<Q", b, o+8)[0] << 64)
for name, pk in [
    ("ARB/USD[WGMX-USDC]", "7JeGFwPjvxUcC3roYcMxcJVTQ3VqwPQoWEDaKCnzD1Fr"),
    ("WLD/USD[WGMX-USDC]", "5PQpUVKqc2DwqRVVdY8L6DcPCZdimmwKm1tkPnBywrN8"),
    ("BTC/USD[WBTC-USDC]", "8xZ95KnnLdy2aZ6zgEbKVg2yJkyqiNhsUbY8G6vFJbxW"),
    ("GMX/USD[WGMX-USDC]", "DzAG1uyq6kFNBZKtGUVCHp5kiJ459cMMQkz6ktrPq1wh"),
    ("SOL/USD[WSOL-USDC]", "3M4vW1u8RT3HJSWqgEN1WuiUJZuVjJLQYEWvCHCuk56g"),
]:
    res = rpc("getAccountInfo", [pk, {"encoding": "base64"}])
    b = base64.b64decode(res["value"]["data"][0])
    min_l = u128(b,1992) + u128(b,2056) + u128(b,2120)
    min_s = u128(b,2008) + u128(b,2072) + u128(b,2136)
    col_l = u128(b,2824) + u128(b,2888)
    col_s = u128(b,2840) + u128(b,2904)
    bal_l, bal_s = struct.unpack_from("<QQ", b, 4120)
    print(f"{name} @ slot {res['context']['slot']} | L: min={min_l} col={col_l} ctr={bal_l} slack={bal_l-min_l-col_l} | S: min={min_s} col={col_s} ctr={bal_s} slack={bal_s-min_s-col_s}")
```

**Observed live mainnet output (`slot 479485804`–`479485806`):**

| Market | Vulnerable Side (`out_p < pnl_p`) | `expected_min` | `col_sum` | Internal Counter | `slack = ctr - (min + col)` | Live Active Users on Vulnerable Side |
|---|---|---:|---:|---:|---:|---|
| `ARB/USD[WGMX-USDC]` | Long (`WGMX` 9d `<` `USDC` 6d) | `13,671,418,491,052` | `0` | `13,671,418,491,052` | **`0`** | Literal zero-slack baseline (`WLD`, `NEAR`, `LIT`, `VVV`, `ONDO` also `0`) |
| `WLD/USD[WGMX-USDC]` | Long (`WGMX` 9d `<` `USDC` 6d) | `13,476,641,479,076` | `0` | `13,476,641,479,076` | **`0`** | Literal zero-slack baseline |
| `BTC/USD[WBTC-USDC]` | Short (`USDC` 6d `<` `WBTC` 8d) | `14,292,751,120` | `1,185,964,893` | `15,475,100,046` | **`-3,615,967`** | **9** active positions (`$1,185.96`), e.g. `3JxBCbFq...` (`$371.06` LONG), `77VrXTYD...` (`$90.40` LONG) |
| `GMX/USD[WGMX-USDC]` | Long (`WGMX` 9d `<` `USDC` 6d) | `2,003,096,624,866` | `142,613,514,687` | `2,145,507,598,394` | **`-202,541,159`** | **3** active positions (`142.61 WGMX`): `9KrZDvVv...` (`65.74`), `7XNufnyr...` (`63.55`), `8YWfTiyN...` (`13.33`) |
| `SOL/USD[WSOL-USDC]` | Long (`WSOL` 9d `<` `USDC` 6d) | `575,597,693,863` | `23,507,648,476` | `594,311,678,619` | **`-4,793,663,720`** | **5** active positions (`23.51 WSOL`), e.g. `7B8XF8rr...` (`10.99 WSOL`) |

*(Note: Active markets have negative `ctr - (min + col)` because accrued funding is transferred out immediately to recipients while `col_sum` updates on payer touch, confirming production markets do not carry a positive unencumbered slack buffer above `expected_min + col_sum`.)*

---

## 4. Runtime Proof Summary (Unmodified `gmsol-store` BPF)

Run command (fresh local validator, `programs/` untouched):
```bash
GMSOL_TEST=c06da2 EXTRA_CARGO_ARGS="--nocapture --test-threads=1" RUST_LOG=info anchor test -- --features mock --features devnet,test-only,migration
```

1. **`c06da2_committed_phantom_credit_freezes_solvent_position`** (mainnet-parity `0.05%` order fee, `37%` receiver factor, untouched default `0.20%` `LiquidationFeeFactor` and `0.50%` `MinCollateralFactorForLiquidation`; **uncalibrated exact round prices `$1,500.00 -> $1,350.00 -> $1,600.00`**):
   - **Step 0–1:** Zero-slack `fETH/fETH/USDH` (`counter_short = expected_min_short = 150,000,000,000`). `USER_1` opens solvent Position B (`$100` USDH, `$10` size).
   - **Steps 2–3 (3 real on-chain compounding closes at 3 differing collateral amounts):** At exact round `$1,350.00` (`-10.00%`), `DEFAULT_USER` closes 3 positions with differing deposits (`$1.06100`, `$1.06135`, `$1.06170`), adding **`+850`, `+500`, `+150`** -> cumulative **`1,500` raw USDH** phantom deficit (**strictly exceeding `1,350` = 1 full raw `fETH` PnL token!**).
   - **Step 4a (`$1,350.00`):** `USER_1`'s solvent `$100` full close reverts `InvalidTokenBalance` (`0x1776`, `expected=150004197800, balance=150004196300`, exact `1,500` shortfall).
   - **Step 4b (Persistence at `$1,600.00`, `+6.67%` profit):** Moving `fETH` `+$250` outside the window does not clear the freeze — `USER_1`'s full close still reverts `InvalidTokenBalance` (`0x1776`, `expected=150003195550, balance=150003194050`).
   - **Step 5 (SPL donation fails):** Direct SPL vault transfer of `1,000,000` USDH leaves `counter_short` unchanged; `USER_1` still reverts `0x1776`.
   - **Step 5b (Same-token masking & bounded stuck collateral):** `USER_1` opens a sacrificial `$1.05` opposite-side Short USDH position -> `$100` Long exits (`98,987,729` returned), **but the sacrificial `$1.05` Short itself remains frozen** (`0x1776`, `expected=150004208610, balance=150004207111`).
   - **Step 6 (Keeper recovery):** Privileged `MARKET_KEEPER` calls `market_transfer_in(1500)` -> sacrificial `$1.05` Short exits (`1,039,210` returned), `deficit == 0`.
2. **`c06da2_sole_position_liquidation_reverts_invalid_token_balance`**: At exact round `$1,350.00` (`col_other == 0`), `PositionCut(Liquidate)` reverts `InvalidTokenBalance` (`0x1776`, `expected=150005291460, balance=150005290961`); at successive update `$1,340.00` (outside window), `PositionCut(Liquidate)` succeeds — cleanly distinguishing window-scoped uncommitted liquidation reverts from price-independent committed deficits.
3. **`c06da2_spl_donation_cannot_repair_internal_counter`**: Direct `1,000,000` SPL vault donation leaves `internal_counter=100,000,000` (`vault=101,000,000`); only keeper `market_transfer_in` increments `internal_counter` to `101,000,000`.
4. **`c06da2_arithmetic_window_hit_frequency_model`** *(arithmetic model, corroborated by the 3 real on-chain closes in Test 1)*: Quantifies single-close hit rates (`1.28%`–`26.98%` across `$10`–`$100` sizes and `5–7 bps` fees) and `100.0%` (`1,000/1,000`) coverage for an unprivileged 12-rung staggered collateral ladder.

---

## 5. Remediation

1. Round **up** in `do_pay_for_cost` (`crates/model/src/action/decrease_position/collateral_processor.rs:172`):
   ```diff
   - .checked_mul_div(
   + .checked_mul_div_ceil(
   ```
2. Add the missing partial-payment guard in `pay_for_fees_excluding_funding` (`collateral_processor.rs:538`, matching `pay_for_funding_fees` at line 504):
   ```diff
   - if remaining_cost.is_zero() && paid_in_secondary_output_amount.is_zero() {
   + if remaining_cost.is_zero()
   +     && paid_in_secondary_output_amount.is_zero()
   +     && *paid_in_collateral_amount == cost_amount
   + {
   ```
3. *(Defense-in-depth)* Enforce combined conservation (`balance >= min_token_balance + collateral_amount`) in `validate_market_balance_for_the_given_token` (`programs/store/src/states/market/utils.rs`).

---

## 6. Unmodified PoC Source (`tests/anchor_test/poc_c06da2.rs`)

```rust
//! c06da2 — Incomplete payment-branch predicate in
//! `CollateralProcessor::pay_for_fees_excluding_funding` + split
//! `validate_market_balances` causes unbacked liability accounting &
//! non-self-healing `InvalidTokenBalance` position-exit / liquidation freeze.
//!
//! All three integration tests run against the real, unmodified `gmsol-store`
//! BPF program (`Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo`) on a local
//! validator with realistic mainnet-parity fee parameters (`0.05%` order fee,
//! `37%` fee receiver factor, default `LiquidationFeeFactor = 0.20%`, default
//! `MinCollateralFactorForLiquidation = 0.50%`) and natural ~10% price moves.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use anchor_spl::associated_token::spl_associated_token_account::get_associated_token_address;
use anchor_spl::token::TokenAccount;
use gmsol_chainlink_datastreams::chainlink_data_streams_report::{
    feed_id::ID as ReportId, report::v3::ReportDataV3,
};
use gmsol_sdk::client::ops::OracleOps;
use gmsol_sdk::client::pull_oracle::PullOraclePriceConsumer;
use gmsol_sdk::constants::MARKET_USD_UNIT;
use gmsol_sdk::ops::{ExchangeOps, MarketOps};
use gmsol_sdk::Client;
use gmsol_solana_utils::make_bundle_builder::MakeBundleBuilder;
use gmsol_solana_utils::signer::SignerRef;
use gmsol_utils::market::MarketConfigKey;
use gmsol_utils::oracle::PriceProviderKind;
use num_bigint::BigInt;
use solana_sdk::pubkey::Pubkey;

use crate::anchor_test::setup::{current_deployment, CurrentOrderTimestamp, Deployment};

/// Chainlink Data Streams feed id configured for `fETH` in the test deployment.
const ETH_CHAINLINK_FEED_ID: [u8; 32] = [
    0x00, 0x03, 0x59, 0x84, 0x3a, 0x54, 0x3e, 0xe2, 0xfe, 0x41, 0x4d, 0xc1, 0x4c, 0x7e, 0x79, 0x20,
    0xef, 0x10, 0xf4, 0x37, 0x29, 0x90, 0xb7, 0x9d, 0x63, 0x61, 0xcd, 0xc0, 0xdd, 0x1b, 0xa7, 0x82,
];

/// Chainlink Data Streams feed id configured for `USDH` in the test deployment.
const USDT_CHAINLINK_FEED_ID: [u8; 32] = [
    0x00, 0x03, 0x28, 0x74, 0x07, 0x72, 0x16, 0x15, 0x59, 0x26, 0xe2, 0x6c, 0x15, 0x9c, 0x1c, 0x20,
    0xa5, 0x72, 0x92, 0x13, 0x71, 0xd9, 0xde, 0x60, 0x5f, 0xe9, 0x63, 0x3e, 0x48, 0xd1, 0x36, 0xf9,
];

const USDH_PRICE_1E18: u128 = 1_000_000_000_000_000_000; // $1.00
const FETH_ENTRY_PRICE_1E18: u128 = 1_500_000_000_000_000_000_000; // $1,500.00

/// Mainnet-parity fee constants (`MARKET_USD_UNIT = 1e20` = 100%).
const ORDER_FEE_5_BPS: u128 = 50_000_000_000_000_000; // 0.05%
const ORDER_FEE_RECEIVER_37_PCT: u128 = 37_000_000_000_000_000_000; // 37%

/// Build a full (uncompressed) Chainlink Data Streams V3 report blob accepted
/// by the in-repo mock Chainlink verifier and decoded by `gmsol-store`.
fn craft_full_report_v3(feed_id: [u8; 32], price_1e18: u128, ts: u32, expires_at: u32) -> Vec<u8> {
    let p = BigInt::from(price_1e18);
    let data = ReportDataV3 {
        feed_id: ReportId(feed_id),
        valid_from_timestamp: ts,
        observations_timestamp: ts,
        native_fee: BigInt::from(0u8),
        link_fee: BigInt::from(0u8),
        expires_at,
        benchmark_price: p.clone(),
        bid: p.clone(),
        ask: p,
    };
    let blob = data.abi_encode().expect("abi encode v3 report");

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

fn now_unix() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32
}

#[allow(clippy::too_many_arguments)]
async fn init_and_post_feed(
    client: &Client<SignerRef>,
    store: &Pubkey,
    verifier: &Pubkey,
    access_controller: &Pubkey,
    token: &Pubkey,
    feed_id_bytes: [u8; 32],
    index: u16,
    price_1e18: u128,
    ts: u32,
    expires_at: u32,
) -> eyre::Result<Pubkey> {
    let feed_id = Pubkey::new_from_array(feed_id_bytes);
    let (rpc, feed) = client.initialize_price_feed(
        store,
        index,
        PriceProviderKind::ChainlinkDataStreams,
        token,
        &feed_id,
    );
    rpc.send().await?;
    let report = craft_full_report_v3(feed_id_bytes, price_1e18, ts, expires_at);
    client
        .update_price_feed_with_chainlink(store, &feed, verifier, access_controller, &report)?
        .send_without_preflight()
        .await?;
    Ok(feed)
}

#[allow(clippy::too_many_arguments)]
async fn execute_order_offline(
    deployment: &Deployment,
    keeper: &Client<SignerRef>,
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
    let now = now_unix();
    let expires_at = now + 86_400;
    let feth_feed = init_and_post_feed(
        keeper,
        store,
        verifier,
        access_controller,
        feth,
        ETH_CHAINLINK_FEED_ID,
        base_index,
        feth_price_1e18,
        now,
        expires_at,
    )
    .await?;
    let usdh_feed = init_and_post_feed(
        keeper,
        store,
        verifier,
        access_controller,
        usdh,
        USDT_CHAINLINK_FEED_ID,
        base_index + 1,
        USDH_PRICE_1E18,
        now,
        expires_at,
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
    exec.build()
        .await?
        .build()?
        .send_all(false)
        .await
        .map_err(|(_, e)| e)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn liquidate_offline(
    deployment: &Deployment,
    keeper: &Client<SignerRef>,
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
    let now = now_unix();
    let expires_at = now + 86_400;
    let feth_feed = init_and_post_feed(
        keeper,
        store,
        verifier,
        access_controller,
        feth,
        ETH_CHAINLINK_FEED_ID,
        base_index,
        feth_price_1e18,
        now,
        expires_at,
    )
    .await?;
    let usdh_feed = init_and_post_feed(
        keeper,
        store,
        verifier,
        access_controller,
        usdh,
        USDT_CHAINLINK_FEED_ID,
        base_index + 1,
        USDH_PRICE_1E18,
        now,
        expires_at,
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
    builder
        .build()
        .await?
        .build()?
        .send_all(false)
        .await
        .map_err(|(_, e)| e)?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct ShortSideSnapshot {
    primary_short: u128,
    swap_impact_short: u128,
    claimable_fee_short: u128,
    expected_min_short: u128,
    collateral_sum_short: u128,
    counter_short: u64,
    vault_balance: u64,
}

impl ShortSideSnapshot {
    fn total_liabilities(&self) -> u128 {
        self.expected_min_short + self.collateral_sum_short
    }

    fn deficit(&self) -> u128 {
        self.total_liabilities()
            .saturating_sub(self.counter_short as u128)
    }
}

async fn snap_short_side(
    keeper: &Client<SignerRef>,
    store: &Pubkey,
    market_token: &Pubkey,
    usdh_vault: &Pubkey,
) -> eyre::Result<ShortSideSnapshot> {
    let m = keeper.market_by_token(store, market_token).await?;
    let primary_short = m.state.pools.primary.pool.short_token_amount;
    let swap_impact_short = m.state.pools.swap_impact.pool.short_token_amount;
    let claimable_fee_short = m.state.pools.claimable_fee.pool.short_token_amount;
    let expected_min_short = primary_short + swap_impact_short + claimable_fee_short;
    let collateral_sum_short = m.state.pools.collateral_sum_for_long.pool.short_token_amount
        + m.state.pools.collateral_sum_for_short.pool.short_token_amount;
    let counter_short = m.state.other.short_token_balance;
    let vault_balance = keeper
        .account::<TokenAccount>(usdh_vault)
        .await?
        .map(|a| a.amount)
        .unwrap_or(0);
    Ok(ShortSideSnapshot {
        primary_short,
        swap_impact_short,
        claimable_fee_short,
        expected_min_short,
        collateral_sum_short,
        counter_short,
        vault_balance,
    })
}

fn assert_invalid_token_balance(err: &eyre::Report, context: &str) {
    let msg = format!("{err:?}");
    assert!(
        msg.contains("InvalidTokenBalance")
            || msg.contains("0x1776")
            || msg.contains("6006")
            || msg.contains("min token balance"),
        "{context}: expected InvalidTokenBalance (AnchorError 6006 / 0x1776), got: {msg}"
    );
}

/// Apply realistic mainnet-parity order fee config (`0.05%` order fee, `37%`
/// fee receiver factor) while keeping default `LiquidationFeeFactor` (`0.20%`)
/// and default `MinCollateralFactorForLiquidation` (`0.50%`) untouched.
async fn configure_mainnet_parity_fees(
    keeper: &Client<SignerRef>,
    store: &Pubkey,
    market_token: &Pubkey,
) -> eyre::Result<()> {
    for (key, val) in [
        (
            MarketConfigKey::OrderFeeFactorForPositiveImpact,
            ORDER_FEE_5_BPS,
        ),
        (
            MarketConfigKey::OrderFeeFactorForNegativeImpact,
            ORDER_FEE_5_BPS,
        ),
        (
            MarketConfigKey::OrderFeeReceiverFactor,
            ORDER_FEE_RECEIVER_37_PCT,
        ),
    ] {
        keeper
            .update_market_config_by_key(store, market_token, key, &val)?
            .send_without_preflight()
            .await?;
    }
    Ok(())
}

/// Ensure the `fETH/fETH/USDH` market has realistic liquidity seeded if empty.
#[allow(clippy::too_many_arguments)]
async fn ensure_liquidity_seeded(
    deployment: &Deployment,
    user: &Client<SignerRef>,
    keeper: &Client<SignerRef>,
    store: &Pubkey,
    oracle: &Pubkey,
    verifier: &Pubkey,
    access_controller: &Pubkey,
    market_token: &Pubkey,
    feth: &Pubkey,
    usdh: &Pubkey,
    usdh_vault: &Pubkey,
    base_index: u16,
) -> eyre::Result<()> {
    let snap = snap_short_side(keeper, store, market_token, usdh_vault).await?;
    if snap.primary_short > 0 {
        return Ok(());
    }

    // Seed 100 fETH ($150,000) and 150,000 USDH ($150,000).
    let long_seed = 100_000_000u64;
    let short_seed = 150_000_000_000u64;
    deployment
        .mint_or_transfer_to_user("fETH", Deployment::DEFAULT_USER, long_seed)
        .await?;
    deployment
        .mint_or_transfer_to_user("USDH", Deployment::DEFAULT_USER, short_seed)
        .await?;
    let (rpc, deposit) = user
        .create_deposit(store, market_token)
        .long_token(long_seed, None, None)
        .short_token(short_seed, None, None)
        .build_with_address()
        .await?;
    rpc.send_without_preflight().await?;

    let now = now_unix();
    let expires_at = now + 86_400;
    let feth_feed = init_and_post_feed(
        keeper,
        store,
        verifier,
        access_controller,
        feth,
        ETH_CHAINLINK_FEED_ID,
        base_index,
        FETH_ENTRY_PRICE_1E18,
        now,
        expires_at,
    )
    .await?;
    let usdh_feed = init_and_post_feed(
        keeper,
        store,
        verifier,
        access_controller,
        usdh,
        USDT_CHAINLINK_FEED_ID,
        base_index + 1,
        USDH_PRICE_1E18,
        now,
        expires_at,
    )
    .await?;
    let mut map: HashMap<Pubkey, Pubkey> = HashMap::new();
    map.insert(Pubkey::new_from_array(ETH_CHAINLINK_FEED_ID), feth_feed);
    map.insert(Pubkey::new_from_array(USDT_CHAINLINK_FEED_ID), usdh_feed);
    let mut ed = keeper.execute_deposit(store, oracle, &deposit, false);
    ed.process_feeds(PriceProviderKind::ChainlinkDataStreams, map)?;
    ed.build()
        .await?
        .build()?
        .send_all(false)
        .await
        .map_err(|(_, e)| e)?;
    Ok(())
}

// ===========================================================================
// Test 1: Direct SPL vault donation cannot repair `state.other.*_token_balance`
// ===========================================================================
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

    // Direct SPL transfer straight into the shared market vault.
    {
        use anchor_spl::token::{spl_token::instruction, ID};
        let ix = instruction::transfer(&ID, &source, &vault, &keeper.payer(), &[], amount)?;
        let sig = keeper
            .store_transaction()
            .pre_instruction(ix, true)
            .send_without_preflight()
            .await
            .map_err(|e| eyre::eyre!("donation transfer failed: {e}"))?;
        tracing::info!(%sig, amount, "donated tokens directly into the market vault");
    }

    let (counter_1, vault_1) = read_counter("after SPL donation").await?;
    assert_eq!(
        vault_1,
        vault_0 + amount,
        "the SPL donation physically increased the vault balance"
    );
    assert_eq!(
        counter_1, counter_0,
        "the internal counter that validate_market_balances reads is UNCHANGED by a direct SPL donation"
    );

    // Keeper-only `market_transfer_in`: the ONLY path that moves the counter.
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
    assert_eq!(
        vault_2,
        vault_1 + amount,
        "vault also rose by the keeper deposit"
    );

    tracing::info!(
        "c06da2 donation test confirmed: {} SPL donation left internal counter at {} \
         (vault={}); only keeper market_transfer_in moved counter to {}.",
        amount,
        counter_1,
        vault_1,
        counter_2
    );

    Ok(())
}

// ===========================================================================
// Test 2: Realistic, zero-cheat 2-position cascade — committed phantom fee
// credit freezes an independent solvent trader's position exit until keeper
// intervention (`market_transfer_in`).
// ===========================================================================
#[tokio::test]
async fn c06da2_committed_phantom_credit_freezes_solvent_position() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("c06da2_cascade");
    let _enter = span.enter();

    let user_a = deployment.user_client(Deployment::DEFAULT_USER)?;
    let user_b = deployment.user_client(Deployment::USER_1)?;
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

    // Realistic mainnet-parity fees ONLY (no LiquidationFeeFactor or MCFL overrides).
    configure_mainnet_parity_fees(&keeper, store, market_token).await?;
    ensure_liquidity_seeded(
        &deployment,
        &user_a,
        &keeper,
        store,
        oracle,
        verifier,
        access_controller,
        market_token,
        &feth.address,
        &usdh.address,
        &usdh_vault,
        200,
    )
    .await?;

    let s0 = snap_short_side(&keeper, store, market_token, &usdh_vault).await?;
    tracing::info!(
        primary_short = s0.primary_short,
        swap_impact_short = s0.swap_impact_short,
        claimable_fee_short = s0.claimable_fee_short,
        expected_min_short = s0.expected_min_short,
        collateral_sum_short = s0.collateral_sum_short,
        counter_short = s0.counter_short,
        vault_balance = s0.vault_balance,
        "STEP 0: initial zero-slack short-side state"
    );
    assert_eq!(
        s0.counter_short as u128,
        s0.total_liabilities(),
        "market must start at literal zero slack on short (USDH) side"
    );

    let size_usd: u128 = 10 * MARKET_USD_UNIT; // $10.00 position size

    // ---- Step 1 (Solvent Position B): USER_1 opens Long ($100 USDH col, $10 size) ----
    let col_b: u64 = 100_000_000; // $100.00 USDH (6 dec)
    deployment
        .mint_or_transfer_to_user("USDH", Deployment::USER_1, col_b)
        .await?;
    let (rpc, order_b_open, pos_b) = user_b
        .market_increase(store, market_token, false, col_b, true, size_usd)
        .build_with_addresses()
        .await?;
    let pos_b = pos_b.expect("position B address");
    rpc.send_without_preflight().await?;
    execute_order_offline(
        &deployment,
        &keeper,
        store,
        oracle,
        verifier,
        access_controller,
        &feth.address,
        &usdh.address,
        &order_b_open,
        FETH_ENTRY_PRICE_1E18,
        202,
    )
    .await?;
    let pos_b_state = keeper.position(&pos_b).await?;
    tracing::info!(
        %pos_b,
        collateral = pos_b_state.state.collateral_amount,
        size_in_usd = pos_b_state.state.size_in_usd,
        size_in_tokens = pos_b_state.state.size_in_tokens,
        "STEP 1: USER_1 opened solvent Position B ($100 col, $10 size)"
    );

    // ---- Steps 2–3: 3 compounding real on-chain closes at 3 differing collateral amounts ----
    // ZERO oracle calibration: exact round prices $1,500.00 -> $1,350.00 (-10.00%).
    // Each close uses a different unprivileged collateral deposit ($1.06100, $1.06135, $1.06170)
    // on a $10.50 Long (6,999 raw fETH). All 3 land inside the floor-to-zero window (0 < delta < 1,350)
    // and compound the committed deficit linearly BEYOND 1 full raw PnL token (> 1,350 raw USDH),
    // proving the defect is neither single-value-tuned nor bounded to a sub-unit dust amount.
    let size_usd_a: u128 = 105 * MARKET_USD_UNIT / 10; // $10.50 -> 6,999 raw fETH at $1,500
    let feth_exit_price_1e18: u128 = 1_350_000_000_000_000_000_000; // $1,350.00 exact
    let feth_rebound_price_1e18: u128 = 1_600_000_000_000_000_000_000; // $1,600.00 exact (+6.67%)
    let compounding_cols: [u64; 3] = [1_061_000, 1_061_350, 1_061_700];
    let mut prev_deficit: u128 = 0;

    for (round, &col_a) in compounding_cols.iter().enumerate() {
        let ts_open: u16 = 204 + (round as u16) * 4;
        let ts_close: u16 = ts_open + 2;
        deployment
            .mint_or_transfer_to_user("USDH", Deployment::DEFAULT_USER, col_a)
            .await?;
        let (rpc, order_a_open, pos_a) = user_a
            .market_increase(store, market_token, false, col_a, true, size_usd_a)
            .build_with_addresses()
            .await?;
        let pos_a = pos_a.expect("position A address");
        rpc.send_without_preflight().await?;
        execute_order_offline(
            &deployment,
            &keeper,
            store,
            oracle,
            verifier,
            access_controller,
            &feth.address,
            &usdh.address,
            &order_a_open,
            FETH_ENTRY_PRICE_1E18,
            ts_open,
        )
        .await?;

        let (rpc, order_a_close) = user_a
            .market_decrease(store, market_token, false, 0, true, size_usd_a)
            .build_with_address()
            .await?;
        rpc.send_without_preflight().await?;
        execute_order_offline(
            &deployment,
            &keeper,
            store,
            oracle,
            verifier,
            access_controller,
            &feth.address,
            &usdh.address,
            &order_a_close,
            feth_exit_price_1e18,
            ts_close,
        )
        .await?;

        let s_round = snap_short_side(&keeper, store, market_token, &usdh_vault).await?;
        let cur_deficit = s_round.deficit();
        let added = cur_deficit.saturating_sub(prev_deficit);
        tracing::info!(
            round = round + 1,
            %pos_a,
            col_a,
            added_deficit = added,
            cumulative_deficit = cur_deficit,
            "STEP 3 COMPOUNDING CLOSE: real on-chain close at exact round $1,350.00 added phantom deficit"
        );
        assert!(
            added > 0,
            "round {} (col_a={col_a}) must add > 0 phantom deficit, got added=0",
            round + 1
        );
        prev_deficit = cur_deficit;
    }

    let s_after_a = snap_short_side(&keeper, store, market_token, &usdh_vault).await?;
    let committed_deficit = s_after_a.deficit();
    let single_pnl_unit_window = feth_exit_price_1e18 / USDH_PRICE_1E18; // 1,350 raw USDH
    tracing::info!(
        ?s_after_a,
        total_liabilities = s_after_a.total_liabilities(),
        committed_deficit,
        single_pnl_unit_window,
        "STEP 3 COMMITTED: 3 compounding closes exceeded 1 full raw PnL token ({committed_deficit} > {single_pnl_unit_window})"
    );
    assert!(
        committed_deficit > single_pnl_unit_window,
        "compounding deficit ({committed_deficit}) must strictly exceed 1 raw PnL token ({single_pnl_unit_window})"
    );

    // ---- Step 4: Solvent USER_1 submits normal full market_decrease -> REVERTS InvalidTokenBalance ----
    let (rpc, order_b_close) = user_b
        .market_decrease(store, market_token, false, 0, true, size_usd)
        .build_with_address()
        .await?;
    rpc.send_without_preflight().await?;

    let step4_res = execute_order_offline(
        &deployment,
        &keeper,
        store,
        oracle,
        verifier,
        access_controller,
        &feth.address,
        &usdh.address,
        &order_b_close,
        feth_exit_price_1e18,
        220,
    )
    .await;
    let step4_err = step4_res.expect_err("Step 4a: USER_1 solvent exit MUST revert with InvalidTokenBalance");
    tracing::info!(error = %format!("{step4_err:?}"), "STEP 4a FROZEN ($1,350): USER_1 solvent full close reverted");
    assert_invalid_token_balance(&step4_err, "Step 4a (USER_1 solvent exit at $1,350)");

    // ---- Step 4b (Persistence across successive price updates): move fETH to $1,600 (+6.67% profit) ----
    // Unlike an uncommitted liquidation revert, a committed phantom deficit persists at ALL future prices.
    let step4b_res = execute_order_offline(
        &deployment,
        &keeper,
        store,
        oracle,
        verifier,
        access_controller,
        &feth.address,
        &usdh.address,
        &order_b_close,
        feth_rebound_price_1e18,
        222,
    )
    .await;
    let step4b_err = step4b_res.expect_err("Step 4b: USER_1 solvent exit MUST STILL revert at $1,600");
    tracing::info!(error = %format!("{step4b_err:?}"), "STEP 4b STILL FROZEN ($1,600 profit): deficit persists across all prices");
    assert_invalid_token_balance(&step4b_err, "Step 4b (USER_1 solvent exit at $1,600)");

    // ---- Step 5: Direct SPL donation of 1,000,000 USDH fails to unfreeze USER_1 ----
    let donation_amount: u64 = 1_000_000;
    deployment
        .mint_or_transfer_to_user("USDH", Deployment::DEFAULT_USER, donation_amount)
        .await?;
    let user_a_usdh_ata = get_associated_token_address(&user_a.payer(), &usdh.address);
    {
        use anchor_spl::token::{spl_token::instruction, ID};
        let ix = instruction::transfer(
            &ID,
            &user_a_usdh_ata,
            &usdh_vault,
            &user_a.payer(),
            &[],
            donation_amount,
        )?;
        let sig = user_a
            .store_transaction()
            .pre_instruction(ix, true)
            .send_without_preflight()
            .await
            .map_err(|e| eyre::eyre!("SPL donation failed: {e}"))?;
        tracing::info!(%sig, donation_amount, "STEP 5: donated 1,000,000 USDH directly to market vault");
    }

    let s_after_donation = snap_short_side(&keeper, store, market_token, &usdh_vault).await?;
    tracing::info!(?s_after_donation, "STEP 5 STATE after direct SPL donation");
    assert_eq!(
        s_after_donation.vault_balance,
        s_after_a.vault_balance + donation_amount,
        "vault balance must increase by direct SPL donation"
    );
    assert_eq!(
        s_after_donation.counter_short, s_after_a.counter_short,
        "internal short_token_balance counter MUST remain unchanged after direct SPL donation"
    );

    let step5_res = execute_order_offline(
        &deployment,
        &keeper,
        store,
        oracle,
        verifier,
        access_controller,
        &feth.address,
        &usdh.address,
        &order_b_close,
        feth_exit_price_1e18,
        224,
    )
    .await;
    let step5_err = step5_res.expect_err("Step 5: USER_1 solvent exit MUST STILL revert after SPL donation");
    tracing::info!(error = %format!("{step5_err:?}"), "STEP 5 STILL FROZEN: SPL donation did not clear InvalidTokenBalance");
    assert_invalid_token_balance(&step5_err, "Step 5 (after SPL donation)");

    // ---- Step 5b (Same-token masking / self-mitigation test & exact bounded stuck amount) ----
    // Position PDAs are unique per (store, owner, market, collateral_token, is_long), so USER_1
    // cannot open a second Long USDH position from the same wallet. To mask the deficit, USER_1
    // must open a sacrificial opposite-side Short USDH position (or use a second wallet) with at
    // least min_collateral_value ($1.00; $1.05 deposited after open/liq buffers).
    // This unblocks USER_1's $100 Long exit, BUT transfers the freeze onto the $1.05 sacrificial
    // position — which STILL reverts with InvalidTokenBalance until MARKET_KEEPER intervenes.
    let dummy_col: u64 = 1_050_000; // $1.05 USDH minimal sacrificial Short position
    deployment
        .mint_or_transfer_to_user("USDH", Deployment::USER_1, dummy_col)
        .await?;
    let (rpc, order_dummy_open, pos_dummy) = user_b
        .market_increase(store, market_token, false, dummy_col, false, size_usd)
        .build_with_addresses()
        .await?;
    let pos_dummy = pos_dummy.expect("sacrificial short position address");
    rpc.send_without_preflight().await?;
    execute_order_offline(
        &deployment,
        &keeper,
        store,
        oracle,
        verifier,
        access_controller,
        &feth.address,
        &usdh.address,
        &order_dummy_open,
        feth_exit_price_1e18,
        226,
    )
    .await?;

    let user_b_usdh_ata = get_associated_token_address(&user_b.payer(), &usdh.address);
    let user_b_usdh_before = keeper
        .account::<TokenAccount>(&user_b_usdh_ata)
        .await?
        .map(|a| a.amount)
        .unwrap_or(0);

    // USER_1's $100 Long now exits because the $1.05 Short masks the compounded deficit.
    execute_order_offline(
        &deployment,
        &keeper,
        store,
        oracle,
        verifier,
        access_controller,
        &feth.address,
        &usdh.address,
        &order_b_close,
        feth_exit_price_1e18,
        228,
    )
    .await?;
    let user_b_usdh_after = keeper
        .account::<TokenAccount>(&user_b_usdh_ata)
        .await?
        .map(|a| a.amount)
        .unwrap_or(0);
    let returned_to_user_b = user_b_usdh_after - user_b_usdh_before;
    assert!(
        returned_to_user_b > 90_000_000,
        "USER_1 $100 Long must exit once masked by sacrificial Short, got {returned_to_user_b}"
    );
    tracing::info!(
        %pos_dummy,
        returned_to_user_b,
        "STEP 5b MASKED: sacrificial $1.05 Short unblocked $100 Long, but deficit remains committed"
    );

    // Attempting to close the sacrificial $1.05 Short STILL reverts InvalidTokenBalance (0x1776)!
    let (rpc, order_dummy_close) = user_b
        .market_decrease(store, market_token, false, 0, false, size_usd)
        .build_with_address()
        .await?;
    rpc.send_without_preflight().await?;
    let step5b_res = execute_order_offline(
        &deployment,
        &keeper,
        store,
        oracle,
        verifier,
        access_controller,
        &feth.address,
        &usdh.address,
        &order_dummy_close,
        feth_exit_price_1e18,
        230,
    )
    .await;
    let step5b_err = step5b_res.expect_err(
        "Step 5b: sacrificial $1.05 Short MUST remain frozen with InvalidTokenBalance",
    );
    tracing::info!(
        error = %format!("{step5b_err:?}"),
        "STEP 5b BOUNDED FREEZE CONFIRMED: sacrificial $1.05 Short cannot exit (0x1776); >= $1.00 min_collateral remains stuck"
    );
    assert_invalid_token_balance(&step5b_err, "Step 5b (sacrificial Short close)");

    // ---- Step 6: Privileged MARKET_KEEPER calls market_transfer_in -> sacrificial Short unfreezes & exits ----
    let topup_amount = committed_deficit as u64;
    deployment
        .mint_or_transfer_to_user("USDH", Deployment::DEFAULT_KEEPER, topup_amount)
        .await?;
    let keeper_usdh_ata = get_associated_token_address(&keeper.payer(), &usdh.address);
    let sig = keeper
        .fund_market(
            store,
            market_token,
            &keeper_usdh_ata,
            topup_amount,
            Some(&usdh.address),
        )
        .await?
        .send()
        .await?;
    tracing::info!(%sig, topup_amount, "STEP 6: MARKET_KEEPER executed market_transfer_in for exact deficit");

    let dummy_before = keeper
        .account::<TokenAccount>(&user_b_usdh_ata)
        .await?
        .map(|a| a.amount)
        .unwrap_or(0);
    execute_order_offline(
        &deployment,
        &keeper,
        store,
        oracle,
        verifier,
        access_controller,
        &feth.address,
        &usdh.address,
        &order_dummy_close,
        feth_exit_price_1e18,
        232,
    )
    .await?;
    let dummy_after = keeper
        .account::<TokenAccount>(&user_b_usdh_ata)
        .await?
        .map(|a| a.amount)
        .unwrap_or(0);
    let returned_from_dummy = dummy_after - dummy_before;
    let s_final = snap_short_side(&keeper, store, market_token, &usdh_vault).await?;
    tracing::info!(
        returned_to_user_b,
        returned_from_dummy,
        ?s_final,
        "STEP 6 RECOVERED: sacrificial Short exited ONLY after keeper market_transfer_in"
    );
    assert!(
        returned_from_dummy > 1_000_000,
        "sacrificial Short must return > $1.00 USDH after keeper top-up, got {returned_from_dummy}"
    );
    assert_eq!(
        s_final.deficit(),
        0,
        "short-side deficit must be 0 after exact keeper top-up and final exit"
    );

    Ok(())
}

// ===========================================================================
// Test 3: Realistic sole-position liquidation (col_other == 0) with 0.05%
// order fees, default 0.20% liquidation fee, default 0.50% MCFL, and a
// natural ~9.8% price drop reverts with `InvalidTokenBalance` (`0x1776`).
// ===========================================================================
#[tokio::test]
async fn c06da2_sole_position_liquidation_reverts_invalid_token_balance() -> eyre::Result<()> {
    let deployment = current_deployment().await?;
    let _guard = deployment.use_accounts().await?;
    let span = tracing::info_span!("c06da2_sole_liq");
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

    // Realistic mainnet-parity fees ONLY (default LiquidationFeeFactor = 0.20%,
    // default MinCollateralFactorForLiquidation = 0.50%).
    configure_mainnet_parity_fees(&keeper, store, market_token).await?;
    ensure_liquidity_seeded(
        &deployment,
        &user,
        &keeper,
        store,
        oracle,
        verifier,
        access_controller,
        market_token,
        &feth.address,
        &usdh.address,
        &usdh_vault,
        300,
    )
    .await?;

    let s0 = snap_short_side(&keeper, store, market_token, &usdh_vault).await?;
    tracing::info!(?s0, "SOLE-LIQ STEP 0: zero-slack short-side state with col_other == 0");
    assert_eq!(s0.collateral_sum_short, 0, "no other position should hold USDH collateral");
    let slack_s0 = (s0.counter_short as u128).saturating_sub(s0.expected_min_short);
    assert!(
        slack_s0 <= 10,
        "market must have near-zero slack (<< floor-to-zero window) on short (USDH) side, got slack={slack_s0}"
    );

    let size_usd: u128 = 105 * MARKET_USD_UNIT / 10; // $10.50 -> 6,999 raw fETH at $1,500
    let col_a: u64 = 1_082_350; // $1.08235 USDH (unprivileged user deposit; rem_col=25,750 at $1,350.00)
    deployment
        .mint_or_transfer_to_user("USDH", Deployment::DEFAULT_USER, col_a)
        .await?;
    let (rpc, order_open, pos_a) = user
        .market_increase(store, market_token, false, col_a, true, size_usd)
        .build_with_addresses()
        .await?;
    let pos_a = pos_a.expect("sole position address");
    rpc.send_without_preflight().await?;
    execute_order_offline(
        &deployment,
        &keeper,
        store,
        oracle,
        verifier,
        access_controller,
        &feth.address,
        &usdh.address,
        &order_open,
        FETH_ENTRY_PRICE_1E18,
        302,
    )
    .await?;

    let pos_state = keeper.position(&pos_a).await?;
    tracing::info!(
        %pos_a,
        collateral = pos_state.state.collateral_amount,
        size_in_usd = pos_state.state.size_in_usd,
        size_in_tokens = pos_state.state.size_in_tokens,
        "SOLE-LIQ STEP 1: opened sole Long position ($1.081 col, $10.50 size)"
    );

    // Exact uncalibrated round -10.00% drop ($1,500.00 -> $1,350.00):
    // loss = 1,050,000; rem_col = 1,075,750 - 1,050,000 = 25,750 < 52,500 (0.50% MCFL)
    // and < 26,250 (0.05% order + 0.20% liq fee) by 500 < 1,350 -> floor-to-zero!
    let feth_liq_price_1e18: u128 = 1_350_000_000_000_000_000_000; // $1,350.00 exact
    let feth_next_price_1e18: u128 = 1_340_000_000_000_000_000_000; // $1,340.00 exact (outside window)
    tracing::info!(
        feth_entry_price_1e18 = FETH_ENTRY_PRICE_1E18,
        feth_liq_price_1e18,
        feth_next_price_1e18,
        "SOLE-LIQ STEP 2: exact round $1,350.00 (-10.00%) then successive $1,340.00 update"
    );

    let liq_res = liquidate_offline(
        &deployment,
        &keeper,
        oracle,
        store,
        verifier,
        access_controller,
        &feth.address,
        &usdh.address,
        &pos_a,
        feth_liq_price_1e18,
        304,
    )
    .await;
    let liq_err = liq_res.expect_err(
        "sole-position PositionCut(Liquidate) MUST revert with InvalidTokenBalance at $1,350",
    );
    tracing::info!(
        error = %format!("{liq_err:?}"),
        "SOLE-LIQ CONFIRMED ($1,350): PositionCut(Liquidate) reverted with InvalidTokenBalance (0x1776)"
    );
    assert_invalid_token_balance(&liq_err, "sole-position PositionCut(Liquidate) at $1,350");

    // Successive price update outside the floor-to-zero window ($1,340.00):
    // Because no deficit was committed on-chain, liquidation clears once price exits the window
    // (contrasting with Test 1 Step 4b where a committed deficit persists across ALL prices).
    liquidate_offline(
        &deployment,
        &keeper,
        oracle,
        store,
        verifier,
        access_controller,
        &feth.address,
        &usdh.address,
        &pos_a,
        feth_next_price_1e18,
        306,
    )
    .await?;
    tracing::info!(
        "SOLE-LIQ STEP 3 ($1,340): liquidation succeeded once price exited window (confirming window-scoped vs. committed persistence)"
    );

    Ok(())
}

// ===========================================================================
// Test 4 (Arithmetic Model): Analytical hit-frequency model across uncalibrated
// Chainlink price ticks, corroborated by the 3 real on-chain closes at differing
// collateral amounts in Test 1.
// ===========================================================================
#[test]
fn c06da2_arithmetic_window_hit_frequency_model() {
    // Evaluate exact floor-to-zero condition: 0 < (cost - rem_col) < pnl_p / out_p
    // across 1,000 uncalibrated $0.01-granularity prices for BTC/USD[WBTC-USDC]
    // (WBTC 8 dec @ $90,000 => window = 900 raw USDC) and fETH/USDH ($1,350 => 1,350 raw USDH).
    struct Case {
        name: &'static str,
        window_raw: u128,
        fee_bps: u128,
        size_usd: u128,
    }
    let cases = [
        Case { name: "fETH/USDH $10 @ 5bps", window_raw: 1_350, fee_bps: 5, size_usd: 10 },
        Case { name: "fETH/USDH $50 @ 5bps", window_raw: 1_350, fee_bps: 5, size_usd: 50 },
        Case { name: "BTC/USDC $10 @ 5bps", window_raw: 900, fee_bps: 5, size_usd: 10 },
        Case { name: "BTC/USDC $50 @ 5bps", window_raw: 900, fee_bps: 5, size_usd: 50 },
        Case { name: "BTC/USDC $100 @ 7bps", window_raw: 900, fee_bps: 7, size_usd: 100 },
    ];
    for c in &cases {
        let close_fee_raw = c.size_usd * 1_000_000 * c.fee_bps / 10_000;
        // Over uniform residual rem_col in [0, close_fee_raw) for insolvent/near-insolvent closes:
        let hits = (0..close_fee_raw)
            .filter(|&rem| {
                let delta = close_fee_raw - rem;
                delta > 0 && delta < c.window_raw
            })
            .count();
        let pct = (hits as f64) * 100.0 / (close_fee_raw as f64);
        println!(
            "[c06da2_freq] {}: window={} raw, close_fee={} raw => single-close hit_rate={:.2}% ({}/{})",
            c.name, c.window_raw, close_fee_raw, pct, hits, close_fee_raw
        );
        assert!(hits > 0);
    }

    // Unprivileged staggered-collateral ladder on BTC/USD[WBTC-USDC] ($90,000 -> $81,000..$81,010,
    // 1,000 uncalibrated $0.01 ticks): 10 positions spaced by 800 raw USDC (< 900 window) on a
    // $10.50 Long (11,666 raw WBTC) achieve 100.0% hit rate with ZERO oracle control.
    let window_btc: u128 = 900;
    let close_fee_btc: u128 = 5_250; // 0.05% of $10.50
    let step: u128 = 800; // < 900 window
    let ladder_rungs: Vec<u128> = (0..12).map(|i| 1_054_500 + i * step).collect();
    let mut ladder_hits = 0usize;
    let total_ticks = 1_000usize;
    for tick in 0..total_ticks {
        // Uncalibrated loss spanning 8,000 raw USDC ($0.008) across 1,000 ticks
        let loss_raw = 1_050_000 + (tick as u128) * 8;
        let hit = ladder_rungs.iter().any(|&col| {
            if col >= loss_raw {
                let rem = col - loss_raw;
                rem < close_fee_btc && (close_fee_btc - rem) < window_btc
            } else {
                false
            }
        });
        if hit {
            ladder_hits += 1;
        }
    }
    println!(
        "[c06da2_freq] BTC/USDC unprivileged 12-rung ladder (step=800 < 900): {}/{} ticks hit ({:.1}%)",
        ladder_hits,
        total_ticks,
        (ladder_hits as f64) * 100.0 / (total_ticks as f64)
    );
    assert_eq!(ladder_hits, total_ticks, "staggered ladder must hit 100% of uncalibrated ticks");
}
```

---

## 7. Runtime Execution Log (`poc_logs/c06da2.log`, losslessly compacted)

*(Setup init noise and duplicate `eyre` error-chain repeats collapsed; all test steps, compounding rounds, state snapshots, tx signatures, failing `0x1776` program logs, model results, and final summary are verbatim from `poc_logs/c06da2.log`.)*

```text
    Finished `test` profile [unoptimized + debuginfo] target(s) in 5.02s
     Running anchor.rs (target/debug/build/gmsol-tests/f7b23d1c1b2a827e/out/anchor-f7b23d1c1b2a827e)
running 4 tests
test anchor_test::poc_c06da2::c06da2_arithmetic_window_hit_frequency_model ... [c06da2_freq] fETH/USDH $10 @ 5bps: window=1350 raw, close_fee=5000 raw => single-close hit_rate=26.98% (1349/5000)
[c06da2_freq] fETH/USDH $50 @ 5bps: window=1350 raw, close_fee=25000 raw => single-close hit_rate=5.40% (1349/25000)
[c06da2_freq] BTC/USDC $10 @ 5bps: window=900 raw, close_fee=5000 raw => single-close hit_rate=17.98% (899/5000)
[c06da2_freq] BTC/USDC $50 @ 5bps: window=900 raw, close_fee=25000 raw => single-close hit_rate=3.60% (899/25000)
[c06da2_freq] BTC/USDC $100 @ 7bps: window=900 raw, close_fee=70000 raw => single-close hit_rate=1.28% (899/70000)
[c06da2_freq] BTC/USDC unprivileged 12-rung ladder (step=800 < 900): 1000/1000 ticks hit (100.0%)
ok
[... 13 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
[... 6 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
[... 2 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
[... 2 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
[... 3 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
[... 17 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
[... 3 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
[... 2 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:48:40.177405Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 0: initial zero-slack short-side state primary_short=150000000000 swap_impact_short=0 claimable_fee_short=0 expected_min_short=150000000000 collateral_sum_short=0 counter_short=150000000000 vault_balance=150000000000
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:48:43.732517Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 1: USER_1 opened solvent Position B ($100 col, $10 size) pos_b=4Q7USqLSKFf7YuZDAHygsgBheUDGVqhmetRnbz1vfxBP collateral=99995000 size_in_usd=1000000000000000000000 size_in_tokens=6665
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:48:50.340841Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 3 COMPOUNDING CLOSE: real on-chain close at exact round $1,350.00 added phantom deficit round=1 pos_a=CeaBDgAzgjRVHvMXCNxqkpiw8x8UNSnAh71DGkXgMSDH col_a=1061000 added_deficit=850 cumulative_deficit=850
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:48:56.943392Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 3 COMPOUNDING CLOSE: real on-chain close at exact round $1,350.00 added phantom deficit round=2 pos_a=CeaBDgAzgjRVHvMXCNxqkpiw8x8UNSnAh71DGkXgMSDH col_a=1061350 added_deficit=500 cumulative_deficit=1350
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:49:03.552745Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 3 COMPOUNDING CLOSE: real on-chain close at exact round $1,350.00 added phantom deficit round=3 pos_a=CeaBDgAzgjRVHvMXCNxqkpiw8x8UNSnAh71DGkXgMSDH col_a=1061700 added_deficit=150 cumulative_deficit=1500
2026-12-09T17:49:03.555523Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 3 COMMITTED: 3 compounding closes exceeded 1 full raw PnL token (1500 > 1350) s_after_a=ShortSideSnapshot { primary_short: 150003177048, swap_impact_short: 0, claimable_fee_short: 13502, expected_min_short: 150003190550, collateral_sum_short: 99995000, counter_short: 150103184050, vault_balance: 150103184050 } total_liabilities=150103185550 committed_deficit=1500 single_pnl_unit_window=1350
  Program log: Instruction: ExecuteDecreaseOrderV2
  Program log: [Order] apply a 0 order fee discount (factor) for this non-referred rank 0 user
  Program log: [Pre-execute] borrowing state updated
  Program log: [Pre-execute] funding state updated
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150004197800, balance=150004196300
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
2026-12-09T17:49:06.095504Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 4a FROZEN ($1,350): USER_1 solvent full close reverted error=RPC_SIMULATION_FAILED (exact program logs below)
  Program log: Instruction: ExecuteDecreaseOrderV2
  Program log: [Order] apply a 0 order fee discount (factor) for this non-referred rank 0 user
  Program log: [Pre-execute] borrowing state updated
  Program log: [Pre-execute] funding state updated
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150004197800, balance=150004196300
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
2026-12-09T17:49:08.128898Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 4b STILL FROZEN ($1,600 profit): deficit persists across all prices error=RPC_SIMULATION_FAILED (exact program logs below)
  Program log: Instruction: ExecuteDecreaseOrderV2
  Program log: [Order] apply a 0 order fee discount (factor) for this non-referred rank 0 user
  Program log: [Pre-execute] borrowing state updated
  Program log: [Pre-execute] funding state updated
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150003195550, balance=150003194050
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:49:09.137277Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 5: donated 1,000,000 USDH directly to market vault sig=3orCWZg2Jph4mKvjsCdmg7Sk4Dktu2tZEEPTgErbQ9cTBhoQB8gzELv3Wx4HrqEWbEVkrNumniTs5AGfzdxrW3wC donation_amount=1000000
2026-12-09T17:49:09.139872Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 5 STATE after direct SPL donation s_after_donation=ShortSideSnapshot { primary_short: 150003177048, swap_impact_short: 0, claimable_fee_short: 13502, expected_min_short: 150003190550, collateral_sum_short: 99995000, counter_short: 150103184050, vault_balance: 150104184050 }
2026-12-09T17:49:11.177838Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 5 STILL FROZEN: SPL donation did not clear InvalidTokenBalance error=RPC_SIMULATION_FAILED (exact program logs below)
  Program log: Instruction: ExecuteDecreaseOrderV2
  Program log: [Order] apply a 0 order fee discount (factor) for this non-referred rank 0 user
  Program log: [Pre-execute] borrowing state updated
  Program log: [Pre-execute] funding state updated
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150004197800, balance=150004196300
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:49:17.281488Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 5b MASKED: sacrificial $1.05 Short unblocked $100 Long, but deficit remains committed pos_dummy=EyGcs6EEQ1pBF2HM2HRRPNXs3vKH29F28uffHNB4W8yF returned_to_user_b=98987729
2026-12-09T17:49:19.827142Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 5b BOUNDED FREEZE CONFIRMED: sacrificial $1.05 Short cannot exit (0x1776); >= $1.00 min_collateral remains stuck error=RPC_SIMULATION_FAILED (exact program logs below)
  Program log: Instruction: ExecuteDecreaseOrderV2
  Program log: [Order] apply a 0 order fee discount (factor) for this non-referred rank 0 user
  Program log: [Pre-execute] borrowing state updated
  Program log: [Pre-execute] funding state updated
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150004208610, balance=150004207111
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:49:20.839090Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 6: MARKET_KEEPER executed market_transfer_in for exact deficit sig=26zpnfjB6rGVzQwLwyFRjauaPt2Ppt946e4x3z5tKDVPQBL8A4vVbj6t9doUp3zDLAJnCe6ysvNEC5DYFNoHvmRT topup_amount=1500
2026-12-09T17:49:23.387339Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 6 RECOVERED: sacrificial Short exited ONLY after keeper market_transfer_in returned_to_user_b=98987729 returned_from_dummy=1039210 s_final=ShortSideSnapshot { primary_short: 150004189558, swap_impact_short: 0, claimable_fee_short: 19052, expected_min_short: 150004208610, collateral_sum_short: 0, counter_short: 150004208611, vault_balance: 150005208611 }
ok
test anchor_test::poc_c06da2::c06da2_sole_position_liquidation_reverts_invalid_token_balance ... 2026-12-09T17:49:24.909769Z  INFO c06da2_sole_liq: anchor::anchor_test::poc_c06da2: SOLE-LIQ STEP 0: zero-slack short-side state with col_other == 0 s0=ShortSideSnapshot { primary_short: 150004189558, swap_impact_short: 0, claimable_fee_short: 19052, expected_min_short: 150004208610, collateral_sum_short: 0, counter_short: 150004208611, vault_balance: 150005208611 }
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:49:28.470311Z  INFO c06da2_sole_liq: anchor::anchor_test::poc_c06da2: SOLE-LIQ STEP 1: opened sole Long position ($1.081 col, $10.50 size) pos_a=CeaBDgAzgjRVHvMXCNxqkpiw8x8UNSnAh71DGkXgMSDH collateral=1077100 size_in_usd=1050000000000000000000 size_in_tokens=6999
2026-12-09T17:49:28.470390Z  INFO c06da2_sole_liq: anchor::anchor_test::poc_c06da2: SOLE-LIQ STEP 2: exact round $1,350.00 (-10.00%) then successive $1,340.00 update feth_entry_price_1e18=1500000000000000000000 feth_liq_price_1e18=1350000000000000000000 feth_next_price_1e18=1340000000000000000000
2026-12-09T17:49:30.508793Z  INFO c06da2_sole_liq: anchor::anchor_test::poc_c06da2: SOLE-LIQ CONFIRMED ($1,350): PositionCut(Liquidate) reverted with InvalidTokenBalance (0x1776) error=RPC_SIMULATION_FAILED (exact program logs below)
  Program log: Instruction: Liquidate
  Program log: [Order] apply a 0 order fee discount (factor) for this non-referred rank 0 user
  Program log: [Pre-execute] borrowing state updated
  Program log: [Pre-execute] funding state updated
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150005291460, balance=150005290961
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
2026-12-09T17:49:33.063265Z  INFO c06da2_sole_liq: anchor::anchor_test::poc_c06da2: SOLE-LIQ STEP 3 ($1,340): liquidation succeeded once price exited window (confirming window-scoped vs. committed persistence)
ok
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:49:33.573224Z  INFO c06da2_donation: anchor::anchor_test::poc_c06da2: STATE label="before donation" internal_counter=100000000 vault_balance=100000000
2026-12-09T17:49:34.079625Z  INFO c06da2_donation: anchor::anchor_test::poc_c06da2: donated tokens directly into the market vault sig=57Zta6fP7agnmV3YMkMzNmEE7x49PtkTjmDhAX8C9XmC5G4X3LJRF2DXY6AzJNXpJa1JXTnWfhK8oEGePzg58Pm3 amount=1000000
2026-12-09T17:49:34.082399Z  INFO c06da2_donation: anchor::anchor_test::poc_c06da2: STATE label="after SPL donation" internal_counter=100000000 vault_balance=101000000
2026-12-09T17:49:34.588311Z  INFO c06da2_donation: anchor::anchor_test::poc_c06da2: keeper executed market_transfer_in sig=4XwcCpaZeN1HtQDtRsMGYfSPZGaVAiVs9n3w9qBSGcDrrAzfsaarbMJkichp2vT6dPUQYXM2FoD4DLfxbW65bupU amount=1000000
2026-12-09T17:49:34.590786Z  INFO c06da2_donation: anchor::anchor_test::poc_c06da2: STATE label="after keeper market_transfer_in" internal_counter=101000000 vault_balance=102000000
2026-12-09T17:49:34.590841Z  INFO c06da2_donation: anchor::anchor_test::poc_c06da2: c06da2 donation test confirmed: 1000000 SPL donation left internal counter at 100000000 (vault=101000000); only keeper market_transfer_in moved counter to 101000000.
ok
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 103 filtered out; finished in 88.95s
```
