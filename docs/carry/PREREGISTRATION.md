# Funding Carry — Pre-registration v1 (backtest)

**Committed:** 2026-12-24, before any carry backtest code was written or run.

## 0. Idea in one paragraph

For one coin, **buy it on spot and short the same quantity on USDT-M perpetual futures**.
The two legs cancel out the price moves. On Binance, when the funding rate is positive the
longs pay the shorts every funding print, so the short leg collects it. The bot holds the
coins whose recent funding has been high, and leaves when funding fades. This doesn't
forecast price direction. The question is whether the funding collected beats the trading
costs, after the rules below.

## 1. Honesty notes

- **The funding data isn't unseen.** The 2020–2026 funding cache was loaded for the v3 funding-fade
  test (`docs/scout/PREREGISTRATION_FUNDING.md`). That test looked at extreme values in
  single hours, not at how much a carry book would earn. It's also public knowledge that
  crypto funding is positive on average. So this backtest is a **feasibility check**,
  not a clean out-of-sample test. The unseen test is the paper forward test, if this one passes.
- **Rules use round, standard numbers, fixed here. No parameter grid, no tuning.**
- **No spot price data in the cache.** The two legs are assumed to move exactly together
  (the basis, the gap between spot and futures prices, is ignored), and every round trip is
  charged an extra basis haircut (§5).

## 2. Data

- Perp 1h bars and 1d bars: `backtest/data_cache/scout_full/{1h,1d}` (Binance USDT-M,
  delisted coins included).
- Funding prints: `backtest/data_cache/scout_full/funding` (`rate` = what was actually paid
  at that print, `f8` = the rate scaled to an 8h basis, used for ranking only).
- Spot availability: the `data.binance.vision` spot monthly-kline archive listing
  (`data/spot/monthly/klines/<SYM>/1d/`). A coin can be held in month M only if a spot
  `<BASE>USDT` file exists for month M. Perp `1000X` / `1000000X` names map to spot `X`
  (the quantity is scaled by the same factor, so the hedge still holds).

## 3. Universe (per UTC day, no look-ahead)

The scout daily universe (`src/scout/universe.py`): ≥ 30 days of history, 30-day average quote
volume ≥ $20M, top 60. **Plus:** a Binance spot USDT pair exists that month (§2).

## 4. Rules (decision every 8h at 00:00, 08:00, 16:00 UTC)

- **Signal:** `trail` = mean of the coin's `f8` prints over the past 7 days (needs ≥ 15 prints).
- **Entry:** coin in universe, `trail ≥ 0.010%` (≈ 11% a year), latest `f8 > 0`,
  not already held. Fill free slots with the highest `trail` first. **At most 5 coins.**
- **Exit:** `trail < 0.003%`, **or** coin leaves the universe, **or** spot pair missing.
- **Hedge reset:** the short perp uses 2× margin (liquidation at about +49%). If the 1h high goes
  **+25% above the entry price**, close both legs at that level and pay a full round trip.
  The coin can re-enter at the next decision if it still qualifies.
- **Sizing:** $10,000 start. Each new position gets 1/5 of current equity. That buys spot
  notional N and posts N/2 perp margin, so N = slot / 1.5. Idle cash earns nothing.
- **Funding cash flow:** at each print while held, the book receives
  `qty × perp close of that hour × rate` (negative rate = the book pays).
- **Price P&L:** zero (the legs cancel; see the basis haircut).

## 5. Costs (each fill, taker)

| Leg | Fee | Slippage |
|---|---|---|
| Spot | 10 bps | 8 bps |
| Perp | 5 bps | 8 bps |

Round trip (4 fills) = 62 bps of N, **plus a 10 bps basis haircut** = **72 bps** per round trip.
Missing funding prints count as 0.

## 6. Test periods

- **Primary:** 2024-01-01 → 2026-09-30 (end of cache). Recent markets, which is what a live bot would face.
- **Info only:** 2021-01-01 → 2023-12-31. Reported, but it can't count toward GO.

## 7. GO criteria (primary period, all required)

| # | Metric | Threshold |
|---|---|---|
| 1 | Net return on capital, annualised | ≥ 8% |
| 2 | Max drawdown of equity | ≤ 5% |
| 3 | Calendar quarters net positive | ≥ 75% |
| 4 | Annualised return without the best coin's funding | ≥ 5% |
| 5 | Both halves (split 2025-05-17) | net positive |

Also reported (info only): fees as a share of gross funding, number of hedge resets, average
coins held, time in market, and a simple baseline: BTC + ETH carry held all the time.

## 8. Decision

**GO** → a pre-registered paper forward test (its own paper book, no real money).
**NO-GO** → carry is closed. The thresholds won't be changed after seeing the result.

## 9. Known gaps (not modelled)

Basis moves beyond the haircut, exchange or custody risk, funding-cap changes, the moment of
liquidation inside a bar, maker fills (they would be cheaper), interest on idle cash
(it would add return), and spot-listing gaps within a month.
