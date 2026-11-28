# ML Regime Gate Replay — Result

Rules: `docs/ml/REGIME_GATE_PREREGISTRATION.md` (committed e40d665 before any test-period
label or replay). Full numbers: `REGIME_GATE_RESULT.json`. Run 2026-11-28.

## Verdicts (as pre-registered)

| Engine | Verdict | ON vs OFF | Timing p (vs 100 time-shifted gates) | Mean max drawdown ON / OFF | Trades ON+OFF |
|---|---|---:|---:|---:|---:|
| **Grid** (ETH, BNB, DOGE, XRP) | **ADDS VALUE (+EV)** | **+$4,112** | **0.04** | 12.7% / 10.5% | 818 |
| **Trend** (BNB, DOGE, XRP) | **NO MATERIAL EFFECT** | +$511 | 0.35 | 0.35% / 0.40% | 183 |

Out-of-sample period 2026-08-16 → 2026-11-26. The deployed models were trained up to 2026-08-15.

## Per coin

| Run | ON | OFF | Time-shifted mean | Max DD ON / OFF |
|---|---:|---:|---:|---:|
| Grid ETH | 32,984 | 30,749 | 32,640 | 10.5% / 9.0% |
| Grid BNB | 20,592 | 20,376 | 19,839 | 13.2% / 13.2% |
| Grid DOGE | 29,819 | 29,914 | 22,079 | 20.6% / 9.9% |
| Grid XRP | 32,895 | 31,141 | 25,251 | 6.6% / 10.0% |
| Trend BNB | 179 | −89 | −51 | 0.1% / 0.2% |
| Trend DOGE | 108 | −303 | −125 | 0.3% / 0.5% |
| Trend XRP | −394 | −225 | −81 | 0.6% / 0.5% |

In-sample period (2025-10-01 → 2026-08-15, inside the model's training data, information
only): grid ON $228,408 vs OFF $230,249 (**−$1,841**; ETH and XRP worse, BNB and DOGE
better). Trend ON −$2,886 vs OFF −$4,159 (better on all three coins).

## What it means, in plain words

1. **Grid: a positive result, but a weak one.** On unseen data, gating the grid with the ML
   labels made more money than no gate (+3.7%), and more than 96 of 100 gates that blocked
   just as often at random times. Random-time blocking actually *hurt* the grid
   (average $99.8k vs $112.2k with no gate). So the labels carry real timing information
   for the grid. But:
   - the gain comes from **XRP and DOGE only**; ETH and BNB show no timing effect;
   - the gate **raised** average drawdown (12.7% vs 10.5%), and doubled it on DOGE;
   - on the training period the same gate made the grid slightly **worse**, so the effect
     isn't stable across periods;
   - the replay's grid fills on 1-hour bars are optimistic (absolute profits of ~$20–33k per
     coin in 3.4 months are far above anything seen live), so treat the size of the effect
     with caution.
2. **Trend: the gate helps by making it trade less, not by good timing.** Trend loses money
   with or without the gate. The gate trims the losses in both periods, but random-time
   gates do about as well (p = 0.35). A simpler rule that just trades less would do the same.
3. **The ML gate is not a meaningful source of profit for the project.** At best it adds a
   small, unstable edge to the grid on two coins.

## Problems found and fixed to make the test valid (before any ON or shifted result was seen)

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

While diagnosing fix 1, I saw "gate off" grid results for BNB. No ON or time-shifted
result was seen before the study ran.

## Limits

One 3.4-month unseen window. Coins replayed independently, each with the full $100k paper
account; the cross-pair position cap isn't modelled. Replay grid fills are optimistic, as
above.
