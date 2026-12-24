# Scout Bot — Go-Live Checklist (paper → real money)

**Written:** 2026-12-24, while the paper forward test runs (started 2026-12-01).
**Goal:** a clear, pass/fail path from the paper test to a real-money bot, so the decision
is quick and objective when the paper verdict arrives (expected around May–June 2027).

Every gate must pass, in order. A failed gate means **stop and fix, or stay on paper**.
Nothing here changes the forward-test rules in `PREREGISTRATION_FORWARD.md`.

> **Note.** The pre-registration says a 40-trade pass "only justifies a longer paper run, not
> real money". Going live after Gate A is the owner's decision, made knowingly. Gates B–E
> exist to keep that step small and reversible.

---

## Gate A — Paper verdict (at 40 closed trades)

**Pre-registered (all required):**
- [ ] Expectancy > +0.10R per trade
- [ ] Profit factor ≥ 1.25
- [ ] Max drawdown ≤ 15% of the $10k paper book
- [ ] Still positive without the best coin
- [ ] Kill switch never fired

**Plumbing (from the interim check):**
- [ ] Missed hourly runs ≤ 5%
- [ ] Every paper trade is reproduced exactly by re-running the backtest code on the same bars

**Reality checks (added for going live; they don't change the paper verdict):**
- [ ] **Not one lucky event:** still positive with the single best trade removed
- [ ] **Pessimistic fills:** re-run the 40 trades with +10 bps worse price on every fill,
      and count a take-profit only if the bar trades at least 0.1% beyond it.
      Expectancy must stay > 0.
- [ ] Trades are spread over at least 3 different calendar months

## Gate B — Live order code, proven on the Binance futures testnet

The scout has no order code today. Build it in a separate module; the paper runner stays unchanged.

- [ ] Entry: short at market (or aggressive limit) only inside the entry zone; otherwise skip (same as paper)
- [ ] Stop: `STOP_MARKET`, `reduceOnly`, placed in the same step as the entry
- [ ] Targets: TP1/TP2/TP3 as `reduceOnly` limit orders (33% / 50% of the rest / the rest)
- [ ] After TP1 fills: stop moved to the entry price (cancel/replace, never two stops)
- [ ] 72h time exit, and a close of everything on the kill switch
- [ ] Isolated margin, leverage ≤ 3×, one-way mode
- [ ] Unique client order ids: a retry never creates a second order
- [ ] On restart: rebuild open positions and orders from the exchange (the exchange is the truth), alert on any mismatch
- [ ] Runs ≥ 2 weeks on testnet: zero unhandled order errors, every testnet trade matches its paper twin
- [ ] Tests for each case above (partial fills, rejected orders, restart mid-trade)

## Gate C — Safety and security

- [ ] Binance API key: **trading only, withdrawals disabled**, IP-whitelisted to the server's Elastic IP
- [ ] Key stored in SSM Parameter Store (like the other secrets), never in git or logs
- [ ] Hard limits enforced in code, not only in config:
  - risk per trade 0.75%, max 3 open positions, max notional per trade
  - 3% daily loss halt, 12% drawdown kill switch
- [ ] Telegram alert for every order placed, filled, failed, or cancelled
- [ ] Manual stop command (e.g. `/scout_stop`): closes all positions and blocks new ones
- [ ] Binance outage / API errors: no new entries; existing stops stay on the exchange
- [ ] **Off-server backup of `data/scout/`** (today the server has no backups)

## Gate D — Small real-money pilot

- [ ] Capital **$500–$1,000**, same 0.75% risk per trade
- [ ] Check Binance minimum order sizes for the coins traded (small size must still be placeable)
- [ ] Paper keeps running in parallel; every live trade is paired with its paper twin
- [ ] After **≥ 20 live trades**, all of:
  - average entry slippage vs paper ≤ 15 bps
  - take-profits that filled in paper also filled live in ≥ 90% of cases
  - live expectancy within 0.15R of paper on the same trades
  - zero losses caused by bugs (wrong size, missing stop, duplicate order)

## Gate E — Scaling and stopping

- [ ] Increase capital **at most 2× per 20 trades**, only while Gate D's checks keep passing
- [ ] **Stop live trading** (back to paper) if any of these happen:
  - rolling 30-trade expectancy < 0
  - drawdown > 12%
  - any bug-caused loss
  - two Gate D checks fail at a review

---

## Timeline (estimate)

| When | What |
|---|---|
| 2027-01-25 | Interim plumbing check (paper) |
| Jan–Apr 2027 | Build and testnet-prove the live order code (Gate B), safety items (Gate C) |
| ~May–Jun 2027 | 40 paper trades → Gate A |
| +2–3 months | Pilot (Gate D) |
