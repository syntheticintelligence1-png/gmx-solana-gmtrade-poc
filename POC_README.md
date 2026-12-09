# GMTrade (`gmx-solana`) — `c06da2` BPF Runtime Proof of Concept

Single-finding runtime PoC branch (`devin/gmtrade-poc-runtime`) for finding **`c06da2`** against the **unmodified compiled `gmsol-store` BPF program** (`Gmso1uvJnLbawvw7yezdfCDcPydwW2s2iqG3w6MDucLo`).

`programs/` is 100% untouched relative to `15bedeb` (which has empty diff vs live mainnet build `8af1e70` on all affected lines).

Full Immunefi submission report: [`C06DA2_IMMUNEFI_REPORT.md`](./C06DA2_IMMUNEFI_REPORT.md).

---

## How to Run

Requires Solana CLI `2.1.21` and Anchor CLI `0.31.1`:

```bash
GMSOL_TEST=c06da2 EXTRA_CARGO_ARGS="--nocapture --test-threads=1" RUST_LOG=info \
  anchor test -- --features mock --features devnet,test-only,migration
```

No external RPC or Chainlink API credentials are required — the tests craft Chainlink Data Streams V3 reports locally against the in-repo `gmsol-mock-chainlink-verifier`.

---

## Included Tests (`tests/anchor_test/poc_c06da2.rs`)

| Test | What It Proves (Unmodified `gmsol-store` BPF) | Observed Runtime Values (`poc_logs/c06da2.log`) |
| :--- | :--- | :--- |
| `c06da2_committed_phantom_credit_freezes_solvent_position` | Under mainnet-parity fees (`0.05%` order fee, `37%` receiver, default `0.20%` liq fee, default `0.50%` MCFL) and natural `-10.38%` fETH drop (`$1,500 -> $1,344.26`), Position A's close commits a **`501` raw USDH** phantom fee deficit masked by solvent `USER_1`'s `$100` collateral (`total_liabilities=150,101,050,501 > counter_short=150,101,050,000`). `USER_1`'s normal full close reverts with `InvalidTokenBalance` (`AnchorError 6006 / 0x1776`, `expected=150002101002, balance=150002100501`). A direct `1,000,000` USDH SPL donation fails to unfreeze (`counter_short` stays `150,101,050,000`, `vault_balance` moves to `150,102,050,000`). Only privileged `MARKET_KEEPER` `market_transfer_in(501)` restores solvency, after which `USER_1`'s close succeeds and returns `98,949,499` raw USDH. | `committed_deficit = 501`, `expected = 150,002,101,002`, `balance = 150,002,100,501`, `returned_to_user_b = 98,949,499` |
| `c06da2_sole_position_liquidation_reverts_invalid_token_balance` | With `col_other == 0` at zero slack (`counter_short = expected_min_short = 150,002,101,002`), under mainnet-parity fees and natural `-10.18%` fETH drop (`$1,500 -> $1,347.26`), `PositionCut(Liquidate)` itself reverts with `InvalidTokenBalance` (`0x1776`). | `expected = 150,003,151,503`, `balance = 150,003,151,002` (`shortfall = 501`) |
| `c06da2_spl_donation_cannot_repair_internal_counter` | Direct SPL transfer of `1,000,000` raw `fETH` into the market vault leaves `state.other.long_token_balance` unchanged (`100,000,000`) while `vault_balance` becomes `101,000,000`; only keeper `market_transfer_in` moves `internal_counter` to `101,000,000` (`vault_balance = 102,000,000`). | `internal_counter: 100,000,000 -> 100,000,000 -> 101,000,000` |

## Captured Log

- [`poc_logs/c06da2.log`](./poc_logs/c06da2.log) — `test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 103 filtered out; finished in 64.42s`.
