# GMTrade (`gmsol-store`) — Finding `c06da2`

**Title:** Incomplete Payment-Branch Predicate in `CollateralProcessor::pay_for_fees_excluding_funding` + Split `validate_market_balances` Causes Unbacked Liability Accounting & Non-Self-Healing `InvalidTokenBalance` Position-Exit / Liquidation Freeze

---

## 1. Scope, Live Program Parity & Immunefi Impact Mapping

- **Target Repository & Program:** `gmsol-labs/gmx-solana` — `gmsol-store` (`Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo`)
- **Live Mainnet Build Parity:** `git diff 8af1e70..15bedeb` across `crates/model/src/action/decrease_position/collateral_processor.rs`, `programs/store/src/states/market/utils.rs`, and `programs/store/src/ops/market.rs` is empty — the verified live mainnet build (`8af1e70`) and `main` HEAD (`15bedeb`) execute identical code on every affected line.
- **Immunefi Verbatim Impact Class:**
  - **Primary:** **`Temporary freezing of funds`** (**High**) — solvent user position exits (`MarketDecrease`) and sole-position liquidations (`PositionCut(Liquidate)`) fail with `InvalidTokenBalance` (`AnchorError 6006 / 0x1776`), and cannot be recovered by any unprivileged user or direct SPL token transfer until a privileged `MARKET_KEEPER` invokes `market_transfer_in`.
  - **Secondary:** **`Griefing (damage to users or protocol)`** (Medium floor) and unbacked GT fee-value accounting surviving post-audit commit `e2aa230` (`fix(model): credit GT from collected fees (#472)`).
- **Prior-Art & Exclusion Clearance:**
  - **Distinct from `#102403` and commit `e2aa230` (`#472`):** Commit `e2aa230` modified `decrease_position/mod.rs` and `params/fee.rs` so `paid_order_and_borrowing_fee_value` is cleared when `clear_uncollected_fees_excluding_funding()` executes in the `else` branch. Here, the defective predicate at `collateral_processor.rs:538` skips the `else` branch entirely, so `clear_uncollected_fees_excluding_funding()` is never invoked even on `15bedeb`.
  - **Branch-predicate state-machine defect (not a rounding error exclusion):** The root defect is an incomplete state-machine branch predicate at `collateral_processor.rs:538` (`if remaining_cost.is_zero() && paid_in_secondary_output_amount.is_zero()`), which omits verifying `*paid_in_collateral_amount == cost_amount`. When secondary-token conversion truncates a non-zero unpaid fee residual to `0`, the branch misclassifies a partial payment as a 100% completed fee payment and mints unbacked pool + claimable-fee liabilities (`fees.for_pool() + fees.for_receiver()`). That internal over-crediting becomes a durable freeze because of two Solana-specific store mechanics (`states/market/utils.rs:20-102` and `lib.rs:1448-1451`).

---

## 2. Exact Root Cause & Source Line Citations

### Component A — Unchecked Floor Conversion in `do_pay_for_cost`
- **File:** `crates/model/src/action/decrease_position/collateral_processor.rs:97-101, 171-213`
- At lines `97-98`, converting `cost` into primary output tokens explicitly rounds **up** (`checked_round_up_div`) so costs are never under-collected.
- However, after primary output and remaining collateral are exhausted (`remaining_cost_in_output_token = delta > 0`), lines `171-178` convert the unpaid residual into the secondary (PnL) token using **floor** division (`checked_mul_div`):

```rust
let mut remaining_cost_in_secondary_output_token = remaining_cost_in_output_token
    .checked_mul_div(
        self.output_token_price().pick_price(false),
        self.pnl_token_price().pick_price(false),
    )
```

- Whenever the collateral token has a lower unit price than the PnL token (`out_p < pnl_p`) and `0 < delta < pnl_p / out_p`:
  - `remaining_cost_in_secondary_output_token` evaluates to **`0`**.
  - Lines `180-207` deduct `0` from `secondary_output_amount` (`paid_in_secondary_output_amount = 0`).
  - Line `209` sets `*cost = 0 * pnl_p = 0`.
  - `do_pay_for_cost` returns `Ok((paid_in_collateral_amount = cost_amount - delta, paid_in_secondary_output_amount = 0))` with `remaining_cost == 0`, so `pay_for_cost` neither reverts with `InsufficientFundsToPayForCosts` (on non-insolvent closes) nor flags `InsolventCloseStep::Fees` (on liquidations / insolvent closes).

### Component B — Defective Full-Payment Branch Predicate in `pay_for_fees_excluding_funding`
- **File:** `crates/model/src/action/decrease_position/collateral_processor.rs:520-571`

```rust
if remaining_cost.is_zero() && paid_in_secondary_output_amount.is_zero() {
    let is_collateral_token_long = processor.state.is_output_token_long;
    processor.market.apply_delta(
        is_collateral_token_long,
        &fees.for_pool()?.to_signed()?,
    )?;
    processor.market.apply_delta_to_claimable_fee_pool(
        is_collateral_token_long,
        &fees.for_receiver()?.to_signed()?,
    )?;
} else {
    processor.pay_to_primary_pool(
        &paid_in_collateral_amount.to_signed()?,
        &paid_in_secondary_output_amount.to_signed()?,
    )?;
    fees.clear_uncollected_fees_excluding_funding();
}
```

- Because `remaining_cost == 0` and `paid_in_secondary_output_amount == 0`, execution enters the **`if` (full-payment) branch** even though `paid_in_collateral_amount == cost_amount - delta < cost_amount`:
  1. `primary_pool + claimable_fee_pool` is credited by the full `cost_amount` instead of `paid_in_collateral_amount`, minting **`+delta` of unbacked internal liability**.
  2. `fees.clear_uncollected_fees_excluding_funding()` is skipped, leaving `paid_order_and_borrowing_fee_value` non-zero (unbacked GT fee credit).

### Component C — Split Conservation Check & Non-Self-Healing Shared-Vault Counter (Solana-Specific)
- **File:** `programs/store/src/states/market/utils.rs:20-102` (invoked at `ops/order.rs:1933, 2287` and `ops/market.rs:386, 446`)
- **Split check masks committed insolvency:** Lines `65-71` assert `balance >= min_token_balance` (where `min_token_balance = primary + swap_impact + claimable_fee`), and lines `91-97` independently assert `balance >= collateral_amount`. It **never** asserts the joint conservation invariant `balance >= min_token_balance + collateral_amount`.
  - **Two-position cascade (`col_B >= delta`):** When Position A settles with `+delta` phantom liability, `balance = min_0 + col_B >= min_0 + delta`, so **`validate_market_balances` passes and the unbacked deficit commits to on-chain state**. When solvent Position B subsequently attempts a normal full close (removing `col_B`), `balance` drops to `min_0 < min_0 + delta` and **reverts with `InvalidTokenBalance` (`AnchorError 6006 / 0x1776`)**.
  - **Sole position (`col_other == 0`):** Even `PositionCut(Liquidate)` on the under-collateralized position immediately reverts with `InvalidTokenBalance` (`0x1776`), leaving the position unliquidatable.
- **Zero permissionless recovery on Solana:** As documented at `states/market/utils.rs:23-26`, Solana uses shared market vaults, so `validate_market_balances` reads **only** the per-market internal counter `market.state.other.{long,short}_token_balance` (never the SPL token vault balance). A direct SPL transfer into the vault does **not** increment `other.{long,short}_token_balance`. The only direct top-up instruction that calls `record_transferred_in_by_token` (`ops/market.rs:116`) is `market_transfer_in`, strictly gated by `#[access_control(internal::Authenticate::only_market_keeper(&ctx))]` (`programs/store/src/lib.rs:1448-1451`).

---

## 3. Verified Live Mainnet Preconditions (Read-Only Snapshot)

Read-only query of `Store@8af1e70` (`Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo`) at slot `479188925`:
- **6 active enabled `[WGMX-USDC]` markets** have literal `slack_L == 0` (`other.long_token_balance == primary + swap_impact + claimable_fee`) and `col_L == 0` (`flags = 17`: `Enabled | GTEnabled`), plus 2 near-zero-slack markets (`TAO = 2`, `ZEC = 16`).
- On these `[WGMX-USDC]` markets, `WGMX` (9 decimals) vs `USDC` (6 decimals) yields `pnl_p / out_p ≈ 66` raw `WGMX` units (`> 0` slack), so a **single** transition commits a deficit exceeding the market's entire slack. On `[BTC/ETH/SOL - USDC]` markets, the window is even larger (`~60..1,500+` raw units).

| Live Market (`flags = 17`) | Mainnet Market PDA | `other.long_token_balance` | `expected_min_long` | `slack_L` | `col_L` |
| :--- | :--- | ---: | ---: | :---: | :---: |
| `ARB/USD[WGMX-USDC]` | `7JeGFwPjvxUcC3roYcMxcJVTQ3VqwPQoWEDaKCnzD1Fr` | `13,671,418,491,052` | `13,671,418,491,052` | **`0`** | `0` |
| `WLD/USD[WGMX-USDC]` | `5PQpUVKqc2DwqRVVdY8L6DcPCZdimmwKm1tkPnBywrN8` | `13,476,698,665,361` | `13,476,698,665,361` | **`0`** | `0` |
| `NEAR/USD[WGMX-USDC]` | `5KVS3XFHHWw9NmiE5yHwuSk4kL4pbEbgce5vMqztbZEy` | `8,617,860,057,966` | `8,617,860,057,966` | **`0`** | `0` |
| `LIT/USD[WGMX-USDC]` | `8tVgfajQ7MYdBZE7qkV1FJHvuS2rZnze5zH2W5xjbwJQ` | `6,821,559,505,596` | `6,821,559,505,596` | **`0`** | `0` |
| `VVV/USD[WGMX-USDC]` | `4ZAyBGrGicEzr9SgrvH7VnwNPHR72wcojctndLgzueM1` | `6,701,331,056,397` | `6,701,331,056,397` | **`0`** | `0` |
| `ONDO/USD[WGMX-USDC]` | `GU9Wx1n9CEF6kuiaTMTz6it2qmSQduAxjo7JeA6RMvod` | `3,509,629,087,627` | `3,509,629,087,627` | **`0`** | `0` |
| `TAO/USD[WGMX-USDC]` | `5ZWsf74tDHZ3BFgsqo6jY3bzoXYAorqgqmkKc3WKvwEs` | `7,199,370,374,102` | `7,199,370,374,100` | **`2`** | `0` |
| `ZEC/USD[WGMX-USDC]` | `6M9j6yA5ADXJZ1qFm5J7bgdS24DayTEHSa2jKoUo8jtd` | `9,741,804,344,441` | `9,741,804,344,425` | **`16`** | `0` |

---

## 4. Local BPF Runtime Reproduction (Zero Edits to `programs/`)

All three tests in `tests/anchor_test/poc_c06da2.rs` execute against the **unmodified compiled `gmsol-store` BPF program** (`Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo`) on a fresh local `solana-test-validator` using **mainnet-parity fee configuration** (`0.05%` order fees, `37%` fee receiver factor, default `0.20%` `LiquidationFeeFactor`, default `0.50%` `MinCollateralFactorForLiquidation`) and realistic prices (`fETH = $1,500`, `USDH = $1`, natural `~10%` drop):

```bash
GMSOL_TEST=c06da2 EXTRA_CARGO_ARGS="--nocapture --test-threads=1" RUST_LOG=info \
  anchor test -- --features mock --features devnet,test-only,migration
```

Full unedited capture: `poc_logs/c06da2.log` (`3 passed; 0 failed; finished in 64.42s`).

### Test 1 — `c06da2_committed_phantom_credit_freezes_solvent_position`

1. **Step 0 (Zero-slack `fETH/fETH/USDH` market):**
   - `primary_short = 150,000,000,000`, `swap_impact_short = 0`, `claimable_fee_short = 0`, `expected_min_short = 150,000,000,000`, `collateral_sum_short = 0`, `counter_short = 150,000,000,000`, `vault_balance = 150,000,000,000`.
2. **Step 1 (Solvent Position B):** `USER_1` opens a `$100` USDH collateral, `$10` size Long (`size_in_tokens = 6,665`, `collateral = 99,995,000` after `5,000` raw USDH `0.05%` open fee).
3. **Step 2 (Calibrated Position A):** `DEFAULT_USER` opens a `$1.05` USDH collateral, `$10` size Long (`size_in_tokens = 6,665`, `collateral = 1,045,000` after `5,000` raw USDH `0.05%` open fee).
4. **Step 3 (Committed Phantom Deficit via Natural `-10.38%` Drop `$1,500.00 -> $1,344.26`):**
   - Position A's full `market_decrease` **succeeds on-chain** because `validate_market_balances` checks `counter_short >= expected_min_short` and `counter_short >= collateral_sum_short` separately (masked by `USER_1`'s `99,995,000` collateral).
   - Post-close on-chain state:
     - `primary_short = 150,001,049,951`, `claimable_fee_short = 5,550`, `expected_min_short = 150,001,055,501`
     - `collateral_sum_short = 99,995,000`
     - `total_liabilities = 150,101,050,501` vs `counter_short = 150,101,050,000`
     - **`committed_deficit = 501` raw USDH** (`$0.000501`).
5. **Step 4 (Solvent User Frozen):** `USER_1` submits a normal full `market_decrease` on their 100% solvent `$98.95`-equity position. Execution **reverts** with `AnchorError 6006 (0x1776)`:
   ```text
   Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150002101002, balance=150002100501
   Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
   Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
   ```
   (`expected - balance = 150,002,101,002 - 150,002,100,501 = 501` raw USDH.)
6. **Step 5 (Direct SPL Donation Fails to Unfreeze):** Donating `1,000,000` raw USDH (`$1.00`, ~2,000x the deficit) directly to the market vault raises `vault_balance` to `150,102,050,000` while `counter_short` stays unchanged at `150,101,050,000`. Re-attempting `USER_1`'s full `market_decrease` **still reverts** with the identical `expected=150002101002, balance=150002100501` (`0x1776`).
7. **Step 6 (Privileged Keeper-Only Recovery):** `MARKET_KEEPER` invokes `market_transfer_in` for the exact `501` raw USDH deficit. Immediately after, `USER_1`'s full `market_decrease` **succeeds**, returning `98,949,499` raw USDH (`$98.949499`) to `USER_1` and restoring `counter_short == expected_min_short == 150,002,101,002`.

### Test 2 — `c06da2_sole_position_liquidation_reverts_invalid_token_balance`

- Starting from zero slack with `col_other == 0` (`counter_short = expected_min_short = 150,002,101,002`), opens a sole Long position (`$1.05` USDH collateral, `$10` size, `collateral = 1,045,000`).
- Under a natural `-10.18%` fETH drop (`$1,500.00 -> $1,347.26`), the position is liquidatable under default `LiquidationFeeFactor = 0.20%` and default `MinCollateralFactorForLiquidation = 0.50%`, with a `501` raw USDH fee shortfall floored to `0` raw fETH.
- `PositionCut(Liquidate)` **reverts** with `AnchorError 6006 (0x1776)`:
  ```text
  Program log: A model error occurred. Error Message: invalid token balance: Less than expected min token balance excluding collateral amount, expected=150003151503, balance=150003151002
  Program log: AnchorError occurred. Error Code: Model. Error Number: 6006. Error Message: model.
  Program Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo failed: custom program error: 0x1776
  ```

### Test 3 — `c06da2_spl_donation_cannot_repair_internal_counter`

- Direct SPL transfer of `1,000,000` raw `fETH` into the market vault moves `vault_balance` from `100,000,000` to `101,000,000` while `internal_counter` remains `100,000,000`.
- Only keeper-authorized `market_transfer_in` for `1,000,000` increments `internal_counter` to `101,000,000` (`vault_balance = 102,000,000`).

### Verbatim Excerpt from `poc_logs/c06da2.log`

```text
STEP 0: initial zero-slack short-side state primary_short=150000000000 swap_impact_short=0 claimable_fee_short=0 expected_min_short=150000000000 collateral_sum_short=0 counter_short=150000000000 vault_balance=150000000000
STEP 1: USER_1 opened solvent Position B ($100 col, $10 size) pos_b=46pW7zCLYrGTSHm9wzZudSXoo5CWu4esREbAjY3DFFvt collateral=99995000 size_in_usd=1000000000000000000000 size_in_tokens=6665
STEP 2: DEFAULT_USER opened Position A ($1.05 col, $10 size) pos_a=7XU4FPP2gPpkLbaxFFo3S3oHt5FSDjk1Nh6v8EHjsYsz collateral=1045000 size_in_usd=1000000000000000000000 size_in_tokens=6665
STEP 3: natural ~10% fETH drop calibrated for floor-to-zero window feth_entry_price_1e18=1500000000000000000000 feth_exit_price_1e18=1344261065266316570000 target_loss_usdh=1040500 target_rem_col=4500
STEP 3 COMMITTED: Position A close succeeded on-chain (masked by USER_1 collateral); strict conservation broken s_after_a=ShortSideSnapshot { primary_short: 150001049951, swap_impact_short: 0, claimable_fee_short: 5550, expected_min_short: 150001055501, collateral_sum_short: 99995000, counter_short: 150101050000, vault_balance: 150101050000 } total_liabilities=150101050501 committed_deficit=501
STEP 4 FROZEN: USER_1 solvent full close reverted ... invalid token balance: Less than expected min token balance excluding collateral amount, expected=150002101002, balance=150002100501
STEP 5: donated 1,000,000 USDH directly to market vault donation_amount=1000000
STEP 5 STATE after direct SPL donation ... counter_short: 150101050000, vault_balance: 150102050000
STEP 5 STILL FROZEN: SPL donation did not clear InvalidTokenBalance ... expected=150002101002, balance=150002100501
STEP 6: MARKET_KEEPER executed market_transfer_in for exact deficit topup_amount=501
STEP 6 RECOVERED: USER_1 solvent exit succeeded ONLY after keeper market_transfer_in user_b_usdh_before=0 user_b_usdh_after=98949499 returned_to_user_b=98949499 s_final=ShortSideSnapshot { primary_short: 150002093602, swap_impact_short: 0, claimable_fee_short: 7400, expected_min_short: 150002101002, collateral_sum_short: 0, counter_short: 150002101002, vault_balance: 150003101002 }
SOLE-LIQ CONFIRMED: PositionCut(Liquidate) reverted with InvalidTokenBalance (0x1776) ... expected=150003151503, balance=150003151002
c06da2 donation test confirmed: 1000000 SPL donation left internal counter at 100000000 (vault=101000000); only keeper market_transfer_in moved counter to 101000000.
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 103 filtered out; finished in 64.42s
```

---

## 5. Minimal Verified Defensive Remediation Patch

```diff
--- a/crates/model/src/action/decrease_position/collateral_processor.rs
+++ b/crates/model/src/action/decrease_position/collateral_processor.rs
@@ -169,7 +169,7 @@ where
         }
 
         let mut remaining_cost_in_secondary_output_token = remaining_cost_in_output_token
-            .checked_mul_div(
+            .checked_mul_div_ceil(
                 self.output_token_price().pick_price(false),
                 self.pnl_token_price().pick_price(false),
             )
@@ -535,7 +535,10 @@ where
                  paid_in_collateral_amount,
                  paid_in_secondary_output_amount,
                  remaining_cost| {
-                    if remaining_cost.is_zero() && paid_in_secondary_output_amount.is_zero() {
+                    if remaining_cost.is_zero()
+                        && paid_in_secondary_output_amount.is_zero()
+                        && *paid_in_collateral_amount == cost_amount
+                    {
                         let is_collateral_token_long = processor.state.is_output_token_long;
                         processor.market.apply_delta(
                             is_collateral_token_long,
```

- **Defense-in-depth Store hardening (optional third hunk):** In `programs/store/src/states/market/utils.rs:65-97`, validate the combined conservation invariant `balance >= min_token_balance.checked_add(collateral_amount)?` so an unbacked liability can never be masked by other open positions' collateral.
