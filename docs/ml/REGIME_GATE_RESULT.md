# ML Regime Gate Replay — Result

> **Latest run (2026-11-30, realistic replay).** After the 30 Nov audit the replay walks each bar
> as four prices (open, low/high in path order, close), applies the live pre-trade checks, and
> reports dropped orders to the strategies (`docs/ml/GRID_TREND_REPLAY_FIXED.md`). Re-running the
> same pre-registered study on it gives the same conclusion:
>
> | Engine | Verdict | ON | OFF | Time-shifted mean | Timing p | Mean max DD ON / OFF |
> |---|---|---:|---:|---:|---:|---:|
> | Grid | **NO MATERIAL EFFECT** | −$26,348 | −$35,402 | −$25,653 | 0.50 | 10.4% / 12.3% |
> | Trend | **RISK BRAKE ONLY** | −$407 | −$1,508 | −$129 | 0.75 | 0.46% / 0.73% |
>
> In both engines, random-time gates did as well as or better than the ML labels. The gate helps
> only by making a losing strategy trade less. In-sample (information only): grid ON −$48,258 vs
> OFF −$52,773; trend ON −$617 vs OFF −$4,750. Numbers: `REGIME_GATE_RESULT.json`. The earlier
> bar-close run below is kept for the record (`REGIME_GATE_RESULT_v2_bar_close_replay.json`).

Rules: `docs/ml/REGIME_GATE_PREREGISTRATION.md` (committed e40d665 before any test-period
label or replay). Full numbers: `REGIME_GATE_RESULT.json`. Run 2026-11-28, corrected
2026-11-29.

> **Correction (2026-11-29).** The first run (kept as `REGIME_GATE_RESULT_v1_INVALID.json`)
> reported "grid: ADDS VALUE". That verdict was an artifact. The replay let grid **sell coins
> it did not hold**, which opened short positions that profited from the 2025–26 decline. The
> live paper exchange rejects such sells. With the replay fixed to match live (a sell fills
> only up to the coins held), the result below replaces it. No rule was changed.

## Verdicts (as pre-registered, corrected replay)

| Engine | Verdict | ON | OFF | Time-shifted mean | Timing p | Mean max DD ON / OFF | Trades ON+OFF |
|---|---|---:|---:|---:|---:|---:|---:|
| **Grid** (ETH, BNB, DOGE, XRP) | **NO MATERIAL EFFECT** | −$29,369 | −$33,426 | −$27,802 | 0.68 | 12.8% / 12.9% | 567 |
| **Trend** (BNB, DOGE, XRP) | **NO MATERIAL EFFECT** | −$107 | −$617 | −$257 | 0.35 | 0.35% / 0.40% | 183 |

Out-of-sample period 2026-08-16 → 2026-11-26. The deployed models were trained up to 2026-08-15.

## Per coin (corrected)

| Run | ON | OFF | Max DD ON / OFF |
|---|---:|---:|---:|
| Grid ETH | −5,449 | −5,326 | 10.1% / 10.1% |
| Grid BNB | −9,093 | −9,057 | 13.1% / 13.1% |
| Grid DOGE | −8,411 | −10,262 | 13.3% / 14.7% |
| Grid XRP | −6,416 | −8,780 | 14.7% / 13.6% |
| Trend BNB | 179 | −89 | 0.1% / 0.2% |
| Trend DOGE | 108 | −303 | 0.3% / 0.5% |
| Trend XRP | −394 | −225 | 0.6% / 0.5% |

In-sample period (inside the model's training data, information only): grid ON −$61,114
vs OFF −$45,966 (the gate **cost** $15k). Trend ON −$2,886 vs OFF −$4,159.

## What it means, in plain words

1. **The ML gate has no timing value.** For both engines, gating at random times did about as
   well as, or better than, gating at the ML's times (grid p = 0.68, trend p = 0.35).
2. **Where the gate "helps", it's because it makes a losing strategy trade less.** Grid and
   trend both lose money in this period, so blocking anything trims losses a little. On the
   training period the gate made the grid *worse*.
3. **The ML regime gate is not a source of profit for the project.** Its live effect is to
   reduce activity, nothing more.

## Problems found and fixed to make the test valid

1. **Frozen indicators (also affects the live bot).** Grid and trend detected new bars by
   the length of the bar window they were given. The live bar cache holds 500 bars and starts
   full after a restart; the replay passes 200. Once the window was full its length never
   changed, so ADX, choppiness, ATR (grid) and EMAs, RSI, MACD, ATR (trend) stopped updating
   until the next restart. New bars are now detected by timestamp, with regression tests.
   **Every earlier grid or trend replay result is invalid**, including the July 2026 regime
   gate replay.
2. **Label window.** The label tool used all history up to each bar; the live pusher uses the
   last 500 bars. It now uses a sliding 500-bar window (option `--window`, default 500).
   Spot check: backfilled labels matched the live pusher's logged values exactly
   (DOGE 0.647, XRP 0.423).
3. **Replay pair lookup.** The replay fell back to an arbitrary coin's tick and step size
   when the coin was passed as `BNBUSDT`. It now matches either spelling.
4. **Trend state leak between replay runs.** The runner deletes the trend position file before
   every run.
5. **Naked sells (found after the first run).** The replay portfolio allowed signed inventory, so
   a grid sell with no coins held opened a short. The live paper exchange clamps sells to the
   coins held, or rejects them. The replay now does the same on spot runs (unit-tested). This
   reversed the grid verdict, as stated in the correction above.

Fixes 1–4 were made before any ON or time-shifted result was seen; while diagnosing fix 1 I saw
"gate off" grid results for BNB. Fix 5 was made after the first full run, because its grid
profits were implausible; the pre-registered rules were applied unchanged to the corrected run.

## Limits

One 3.4-month unseen window. Coins replayed independently, each with the full $100k paper
account; the cross-pair position cap isn't modelled. Limit orders fill whenever a 1-hour bar's
range crosses them, which is still somewhat optimistic.
