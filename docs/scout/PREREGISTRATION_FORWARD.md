# Scout Bot — Pre-registration v4: paper forward test (short-only breakdowns)

**Committed:** 2026-11-30, before the paper runner has produced a single live signal.
**Parent:** `PREREGISTRATION_SHORT.md` (v2). Its rules apply **except** where listed here.

## 0. Why this exists (and what it is not)

v2 was **NO-GO** (`SHORT_ONLY_CONCLUSION.md`): +0.147R on unseen 2021–23 data, but only
138 trades and p = 0.083 vs random shorts, and −0.05R on 2023–26. The pre-registered
decision was "no Phase 2".

On 2026-11-30 the owner chose to run the v2 detector on **paper money only** as a forward
test, rather than drop it. This is a **user decision outside the original research gate**,
not a pass of it. No real money is at risk. Nothing here may be used to argue the backtest
passed.

What a forward test can add: data the detector has never seen, with real-time bars, and a
check that the live code produces the same trades as the backtest code would.

## 1. What runs

| Item | Value (fixed) |
|---|---|
| Detector | A breakout, **short side only** |
| Cell | Default `rvol_min = 2.0`, `stop_atr = 1.5` (no per-fold re-selection — there is no train window live) |
| Universe | Binance USDT-M perps, top 60 by 30-day avg quote volume ≥ $20M, ≥ 30 days old (same code: `src/scout/universe.py`) |
| Market state | Same code (`src/scout/market_state.py`); shorts in RISK_OFF (full size) and NEUTRAL (half size) |
| Bars | Binance USDT-M public REST 1h klines, closed bars only, run ~1 min after each hour |
| Entry | Next-bar open inside the entry zone, else skipped ("chased") |
| Exits | Same ladder as `backtest/scout/sim.py`: TP1 (1R) close 33% + stop → entry; TP2 (2R) close 50% of rest; TP3 (3R) close rest; stop checked first; 72h max hold |
| Portfolio | $10,000 paper budget, 0.75% risk per trade, ≤ $7,500 notional, ≤ 3 open, 1 per coin, 12h cooldown after a stop, correlation cap 0.75, 3% daily loss halt |
| Costs | 5 bps fee + 8 bps slippage per fill, funding 0.01%/8h (same as backtest) |

The live runner calls the **same** functions as the backtest (`features.hourly_features`,
`panel.compute_rank`, `market_state.classify`, `setups.detect_breakout`, `sim` rules). Fills
are simulated on the closed Binance bars with the backtest rules, so live and backtest
results are directly comparable.

## 2. Safety rails (automatic)

- **Paper only.** The runner has no exchange keys and no order code.
- **Kill switch:** after ≥ 30 closed trades, if rolling 30-trade expectancy < 0R **or**
  drawdown > 12% of budget → auto-pause + Telegram alert. Resume needs a manual action.
- **Stale data:** if the latest closed BTC bar is > 2h old, skip the run (never trade on old bars).

## 3. Checkpoints and verdict

| When | What is judged |
|---|---|
| **Interim — 2027-01-25 (8 weeks)** | Plumbing only: runner healthy, no missed hours > 5%, every live trade reproducible by re-running the backtest code on the same bars. Expect only ~15 trades — **no edge verdict at this point.** |
| **Verdict — at 40 closed trades** (≈ 5–6 months at the 2023–26 rate of ~7/month) | All required: expectancy > 0.10R, profit factor ≥ 1.25, max drawdown ≤ 15%, positive without the best coin. |

If the verdict fails, or the kill switch fires, the scout stays off for good. Thresholds
are not changed after live data arrives. Passing the verdict would still only justify a
longer paper run, not real money: 40 trades cannot rule out luck.

## 4. Output

- `data/scout_journal.db` on the server: every run (market state, universe size), every
  candidate (taken or skipped, with reason), every trade and every fill.
- Telegram `🔭 SCOUT` alerts on entries, exits, kill switch; daily digest.

## 5. Operations (not part of the rules)

- Code: `src/scout/runner.py` (hourly loop), `src/scout/live_data.py` (Binance public REST,
  bar cache in `data/scout/bars/`, polite to the 2400/min weight limit, stops on 429/418),
  `src/scout/report.py` (Telegram `/scout`).
- Container: `scout-bot` in `docker-compose.rust.yml` (signal-listener image,
  `entrypoint: python -m src.scout.runner`, `SCOUT_START=2026-12-01`, 768 MB limit).
- On the server:
  `docker exec trading-scout-bot python -m src.scout.runner status` (or `pause` / `resume`).
- Journal: `sqlite3 data/scout/scout_journal.db "select * from trades"` — tables `trades`,
  `candidates` (taken / skipped / pending), `runs` (one row per hourly run).
- The scout's P&L is a separate $10k paper book. It is **not** written to `data/trades.db`
  and does not change the main paper account or `/pnl_all`.
