# GMTrade (gmx-solana) — Runtime PoCs for 4 bounty findings

These are **runnable, end-to-end runtime proofs** for four GMTrade findings, driven as
real Solana instructions against the **real deployed `gmsol-store` program** on a local
validator. 10 integration tests, all passing.

## Honest statement of the runtime environment

- The programs under test are the **real audited bytecode** from this repo
  (base commit `15bedeb8be949184e248bd502a2d46b154176e0b`). **Nothing under `programs/`
  is modified** — no changes to `gmsol-store`, `gmsol-treasury`, or `liquidity-provider`.
- This is a **local-validator** execution of that bytecode, **not** a true cloned
  live-mainnet account fork. Solana cannot impersonate arbitrary mainnet signers the way
  an EVM fork can.
- Oracle prices are posted through the repo's **in-repo mock Chainlink verifier** with
  **deterministic** Chainlink Data Streams reports (V3 for prices, V8 for market-status),
  because live Pyth Hermes (HTTP 401) and Chainlink Data Streams (HTTP 403) are not
  reachable from this environment. The mock verifier is the same oracle surface the
  store validates against.

## What was changed (outside `programs/`)

- `tests/anchor_test/poc_c45f8b.rs`, `poc_fd2a68.rs`, `poc_c06da2.rs`, `poc_a65655.rs` — the PoCs.
- `tests/anchor_test/setup.rs` — added an all-Chainlink `fETH/USDH/USDH` market (index-only
  closeable) so a65655's weekend close is reachable; wired the PoC modules.
- `tests/anchor_test/mod.rs`, `tests/Cargo.toml`, `Cargo.lock` — module/dep wiring.
- `crates/sdk/src/client/ops/exchange/order.rs` — a one-line **client-side** setter
  (`PositionCutBuilder::recent_timestamp`) so an offline liquidation can use the validator
  clock (the order builder already had this). Client SDK only; no program behavior changed.

## The 10 tests

### c45f8b — oracle accepts split prices for one feed id (Medium)
- `c45f8b_oracle_accepts_split_prices_for_one_feed_id` — two PriceFeed accounts with the
  **same feed id** each accept a genuine, individually-valid Chainlink V3 report at
  different prices/timestamps; no cross-feed consistency check.
- `c45f8b_inflated_lp_stake_value_via_chosen_feed` — staking the **same** GM amount twice,
  changing only which valid same-feed-id fETH feed is passed, records **+2.00%**
  `staked_value_usd` for an identical stake.

### fd2a68 — permanent GLV freeze (Critical)
- `fd2a68_market_transfer_in_does_not_restore_primary_pool` — keeper `market_transfer_in`
  moves the vault + balance counter but leaves the **Primary pool** (what `pool_value()`
  reads) at 0 — no repair path.
- `fd2a68_glv_market_cannot_be_removed_while_balance_nonzero` — `remove_glv_market` reverts
  `PreconditionsAreNotMet` once the GLV holds GM (control: succeeds at zero balance) — no eviction path.
- `fd2a68_open_interest_via_offline_chainlink_order` — real `market_increase` executes with
  deterministic Chainlink prices: OI 0 -> 1e23.
- `fd2a68_drain_long_liquidity_with_open_interest` — a winning long's close pulls fETH out of
  the long leg while OI stays positive.

### c06da2 — phantom fee credit -> InvalidTokenBalance freeze (High)
- `c06da2_spl_donation_cannot_repair_internal_counter` — a direct SPL donation raises the
  vault balance but **not** the internal counter `validate_market_balances` reads; only the
  keeper-only `market_transfer_in` moves it (freeze is unrepairable by a user).
- `c06da2_floor_to_zero_phantom_credit_freezes_market` — a forced liquidation (order fee 0;
  `MinCollateralFactorForLiquidation` raised to force the cut; 50% `LiquidationFeeFactor`;
  fETH priced 10,000x the USDH collateral so the secondary-token residual **floors to zero**).
  The fee's calibrated exactly: a solvent forced liquidation measures the on-chain fee
  (`5,000,010,042` USDH units); the trigger position is collateralized one floor-window below
  it (`5,000,002,542`). The liquidation reverts with the real **`InvalidTokenBalance`**
  (Model error `6006` / `0x1776`): expected min balance `100,000,020,233` vs vault
  `100,000,012,682` — a `7,551`-unit shortfall equal to the floored residual.

### a65655 — weekend borrowing fees erased / retroactively overcharged (High)
- `a65655_update_closed_state_does_not_checkpoint_borrowing` — the keeper's real
  `update_closed_state` leaves the borrowing clock and cumulative factor unchanged.
- `a65655_weekend_close_reopen_erases_and_overcharges_borrowing` — genuine Chainlink **V8**
  market-status reports flip the on-chain `Closed` flag false->true->false. Neither transition
  checkpoints: `11,841,811,826,559,204` of cumulative borrowing factor is **erased** and
  `12,828,629,478,772,471` is **retroactively overcharged** (86.7% of that window's charge).

## How to run

Toolchain: Solana CLI `2.1.21`, Anchor CLI `0.31.1`.

```bash
# build the programs once
anchor build

# run a finding's PoCs on a clean validator (GMSOL_TEST is a name filter)
GMSOL_TEST=c45f8b EXTRA_CARGO_ARGS=--nocapture RUST_LOG=info \
  anchor test -- --features mock --features devnet,test-only,migration
# repeat with GMSOL_TEST=fd2a68 / c06da2 / a65655
```

Full captured run logs for all four findings are in [`poc_logs/`](./poc_logs/).
