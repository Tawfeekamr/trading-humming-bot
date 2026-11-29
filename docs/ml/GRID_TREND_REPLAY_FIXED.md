# Grid and Trend Replay on the Fixed Code (2026-11-29, updated 2026-11-30)

> **Update 2026-11-30: realistic replay.** After the audit, the replay also walks each bar as
> four prices (open, low/high in path order, close), applies the live pre-trade checks, reports
> dropped orders to the strategies, and keeps trend state per run. Grid sells are sized from the
> coins held. Numbers: `GRID_TREND_REPLAY_REALISTIC.json`.
>
> | Run | Unseen 2026-08-16 → 11-26 | Trades | Full 2025-10-01 → 2026-11-26 | Trades | Coin price (full) |
> |---|---:|---:|---:|---:|---:|
> | Grid ETH | −4.1% | 7 | −5.2% | 54 | −59.3% |
> | Grid BNB | −7.4% | 3 | −13.4% | 35 | −45.3% |
> | Grid DOGE | −10.1% | 21 | −17.3% | 115 | −75.7% |
> | Grid XRP | −4.7% | 26 | −7.5% | 93 | −66.7% |
> | Trend BNB | +0.06% | 41 | +0.43% (PF 1.26) | 176 | |
> | Trend DOGE | +0.05% | 43 | +0.46% (PF 1.12) | 192 | |
> | Trend XRP | −0.52% | 45 | −0.25% (PF 0.97) | 219 | |
>
> The grid still loses on every coin in both periods, so it is switched off in config
> (`grid.enabled: false`). Trend is roughly flat: slightly positive on BNB and DOGE over 14
> months, slightly negative on XRP, with small dollar amounts because its positions are small.

Both engines replayed as they run live (live config, ML regime gate on with labels from the
deployed models), before and after two replay/engine fixes. Each coin starts with the $100k
paper account. Numbers: `GRID_TREND_REPLAY_FIXED.json`.

## The two fixes

1. **Frozen indicators (engine bug, live too).** Grid and trend detected new bars by the
   length of the bar window they were given. The live bar cache holds 500 bars and starts full
   after a restart; the replay passes 200. Once full, the length never changed, so the grid's
   ADX, choppiness and ATR, and trend's EMAs, RSI, MACD and ATR, stopped updating until the
   next restart. Now new bars are detected by timestamp.
2. **Naked sells (replay bug only).** The replay let a sell with no coins held open a short.
   The live paper exchange clamps or rejects such sells. The replay now does the same on spot.

## Results — unseen period 2026-08-16 → 2026-11-26

| Run | Old code | Fixed code | Trades | Win rate | Profit factor | Max DD | Coin price |
|---|---:|---:|---:|---:|---:|---:|---:|
| Grid ETH | +37.2% | **−5.5%** | 70 | 59% | 0.36 | 10.1% | −10.2% |
| Grid BNB | +26.5% | **−9.1%** | 52 | 58% | 0.31 | 13.1% | −8.8% |
| Grid DOGE | +36.3% | **−8.4%** | 89 | 52% | 0.32 | 13.3% | −19.0% |
| Grid XRP | +39.5% | **−6.4%** | 75 | 48% | 0.47 | 14.7% | −5.8% |
| Trend BNB | 0 trades | +0.18% | 27 | 74% | 1.75 | 0.2% | −8.8% |
| Trend DOGE | 0 trades | +0.11% | 23 | 61% | 1.27 | 0.3% | −19.0% |
| Trend XRP | 0 trades | −0.39% | 26 | 46% | 0.57 | 0.6% | −5.8% |

## Results — full period 2025-10-01 → 2026-11-26

| Run | Old code | Fixed code | Trades | Profit factor | Max DD | Coin price |
|---|---:|---:|---:|---:|---:|---:|
| Grid ETH | 0 trades | **−12.9%** | 263 | 0.56 | 16.4% | −59.3% |
| Grid BNB | 0 trades | **−5.3%** | 212 | 0.99 | 10.6% | −45.3% |
| Grid DOGE | 0 trades | **−22.4%** | 369 | 0.49 | 24.8% | −75.7% |
| Grid XRP | 0 trades | **−14.4%** | 330 | 0.66 | 23.6% | −66.7% |
| Trend BNB | 0 trades | −0.17% | 113 | 0.93 | 0.8% | −45.3% |
| Trend DOGE | 0 trades | −0.90% | 116 | 0.77 | 1.7% | −75.7% |
| Trend XRP | 0 trades | −0.18% | 133 | 0.97 | 1.4% | −66.7% |

## What it means

1. **The old replays were fiction.** Frozen indicators made results depend on the start date
   (0 trades or many), and naked sells turned a falling market into large grid profits.
2. **With the fixes, the grid loses money on every coin in both periods**, though less than
   simply holding the coins. A grid buys as price falls and has no stop, so in a long decline
   it accumulates losing inventory.
3. **Trend barely moves** (well under 1% either way). Its position sizes are small, and it
   doesn't trade short.
4. **The frozen-indicator bug was, by accident, protecting the live account.** With stale
   indicators the live grid stayed paused for long stretches. Fixing the bug lets the grid
   trade as designed, and in this market the design loses.
