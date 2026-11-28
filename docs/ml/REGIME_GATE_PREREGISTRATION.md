# ML Regime Gate Replay — Pre-registration

**Committed:** 2026-11-28, before any regime labels were generated for the test period and
before any replay in this study was run.

## 1. Question

Does the deployed ML regime gate improve the live grid and trend engines **on data the
model never saw**? And if it does, is that because it **picks the right moments**, or only
because blocking some of the time means trading less?

## 2. What the gate does (as deployed, `config/strategy.yaml`)

- **Trend:** blocks new entries when ML says Ranging or Danger with confidence ≥ 0.55.
- **Grid:** pauses when ML says Danger (confidence ≥ 0.55) or Trending (≥ 0.75).
  Otherwise the technical gates decide.
- ML can only block. It never opens a trade.

## 3. Data and period

- **Models:** the deployed `models/regime_<PAIR>_clean.pkl`. Their metadata says
  `train_start 2024-08-25`, `train_end 2026-08-15`.
- **Primary (out-of-sample) period:** **2026-08-16 → 2026-11-26** (1h bars). Earlier bars
  are used only as indicator history (each label uses bars up to its own bar, no lookahead).
- **Labels:** `src.ml.regime_labels_backfill`, which reuses the live regime-pusher
  pipeline (same features, same models, same 500-bar window). It runs in an environment
  pinned to the production versions (scikit-learn 1.6.1, pandas 2.3.3, numpy 2.2.6,
  pandas_ta 0.4.71b0).
- **Prices:** Binance spot 1h bars via the replay harness (`backtest_replay`).
- **Information only (contaminated, not a GO input):** 2025-10-01 → 2026-08-15, which is
  inside the model's training period.

## 4. Engines and arms

Engine/pair runs, as live: **grid** on ETH, BNB, DOGE, XRP; **trend** on BNB, DOGE, XRP.
Live config, unchanged. Each pair is replayed independently. The cross-pair
`max_positions` cap isn't modelled; this is the same in every arm.

| Arm | Regime input |
|---|---|
| **ON** | Real labels from the deployed models (`--regime-file`) |
| **OFF** | No labels (regime = None → technical gates only) |
| **SHIFTED ×100** | The same labels, circularly shifted in time within the period by a random offset (uniform between 7 days and period length − 7 days, one offset per run applied to all pairs, seed 20261128). This keeps how often and how long the gate blocks, but breaks its link to real market moments |

Costs, fills and everything else are the replay's defaults, identical across arms.

## 5. Metrics

Per engine, summed over its pairs:

- **P&L** = Σ(end equity − start equity) in USD.
- **ΔP&L** = P&L(ON) − P&L(OFF).
- **Max drawdown %**, per pair and the mean over pairs.
- **Trades**, ON and OFF.
- **Timing p-value** = share of SHIFTED runs with P&L ≥ P&L(ON).

Engine capital for the % thresholds: grid $40,000 per pair, trend $25,000 per pair.

## 6. Verdict per engine (fixed in advance)

1. **INCONCLUSIVE** if trades(ON) + trades(OFF) < 20. Too little activity to judge.
2. **ADDS VALUE (+EV):** ΔP&L > 0 **and** timing p ≤ 0.10.
3. **RISK BRAKE ONLY:** mean max-drawdown(ON) is at least 20% (relative) below OFF,
   **and** ΔP&L ≥ −0.5% of engine capital (summed over pairs).
4. **COSTS MONEY:** ΔP&L < −0.5% of engine capital.
5. **NO MATERIAL EFFECT:** anything else.

If both 2 and 3 apply, the verdict is ADDS VALUE. Pair-level results are reported. If
fewer than half the pairs share the sign of ΔP&L, the verdict is labelled "mixed across
pairs".

## 7. What is not changed by the result

This study only measures. Changing or removing the gate would be a separate decision,
taken after reading the result.

## 8. Output

`docs/ml/REGIME_GATE_RESULT.md` + `.json`.
