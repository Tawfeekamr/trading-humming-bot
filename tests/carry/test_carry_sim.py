"""Synthetic checks of the funding-carry simulator (backtest/carry/sim.py)."""
import numpy as np
import pandas as pd
import pytest

from backtest.carry.sim import CarryParams, CoinData, decision_grid, metrics, run_carry
from backtest.carry.spot import map_spot, spot_candidates

START = "2024-01-01"


def make_coin(rate_fn, price_fn=lambda t: 100.0, days=30, start=START):
    t0 = pd.Timestamp(start, tz="UTC") - pd.Timedelta(days=10)
    prints = pd.date_range(t0, periods=(days + 10) * 3, freq="8h")
    rates = np.array([rate_fn(t) for t in prints], dtype=float)
    funding = pd.DataFrame({"time": prints, "interval_h": 8.0, "rate": rates, "f8": rates})
    hours = pd.date_range(t0, periods=(days + 10) * 24, freq="1h")
    close = np.array([price_fn(t) for t in hours], dtype=float)
    bars = pd.DataFrame({"high": close, "close": close}, index=hours)
    return CoinData.from_frames(funding, bars)


def always(_t, _s):
    return True


def test_constant_funding_accrues_minus_costs():
    p = CarryParams(max_positions=1)
    coins = {"AAAUSDT": make_coin(lambda t: 0.0002)}
    dec = decision_grid(START, "2024-01-11")            # 31 decisions, 30 windows
    res = run_carry(coins, dec, always, p)
    notional = p.start_equity / (1 + p.margin_ratio)
    # Entry cost is charged first, then 1 print per 8h window on qty*price = notional.
    expected = p.start_equity - notional * p.entry_cost + (len(dec) - 1) * notional * 0.0002 - notional * p.exit_cost
    assert res.equity.iloc[-1] == pytest.approx(expected, rel=1e-9)
    assert res.round_trips == 1 and res.resets == 0


def test_below_entry_threshold_never_trades():
    coins = {"AAAUSDT": make_coin(lambda t: 0.00005)}   # 0.005% < 0.010% entry
    res = run_carry(coins, decision_grid(START, "2024-01-11"), always, CarryParams())
    assert res.round_trips == 0
    assert res.equity.iloc[-1] == pytest.approx(CarryParams().start_equity)


def test_ineligible_coin_is_not_entered():
    coins = {"AAAUSDT": make_coin(lambda t: 0.0005)}
    res = run_carry(coins, decision_grid(START, "2024-01-11"), lambda t, s: False, CarryParams())
    assert res.round_trips == 0


def test_exit_when_funding_fades():
    cut = pd.Timestamp("2024-01-05", tz="UTC")
    coins = {"AAAUSDT": make_coin(lambda t: 0.0003 if t < cut else -0.0001)}
    res = run_carry(coins, decision_grid(START, "2024-01-20"), always, CarryParams(max_positions=1))
    # Held at the start, closed once the 7-day mean drops below 0.003%, not re-entered.
    assert res.round_trips == 1
    assert res.held_count.iloc[0] == 1 and res.held_count.iloc[-2] == 0


def test_hedge_reset_on_price_spike():
    spike = pd.Timestamp("2024-01-03 05:00", tz="UTC")
    coins = {"AAAUSDT": make_coin(lambda t: 0.0002, lambda t: 100.0 if t < spike else 130.0)}
    res = run_carry(coins, decision_grid(START, "2024-01-11"), always, CarryParams(max_positions=1))
    assert res.resets == 1
    assert res.round_trips >= 2           # reset close + final close after re-entry


def test_best_coin_ranked_first_and_slot_cap():
    coins = {"LOWUSDT": make_coin(lambda t: 0.00015), "HIGHUSDT": make_coin(lambda t: 0.0006)}
    res = run_carry(coins, decision_grid(START, "2024-01-11"), always, CarryParams(max_positions=1))
    assert set(res.funding_by_coin) == {"HIGHUSDT"}


def test_metrics_shape():
    coins = {"AAAUSDT": make_coin(lambda t: 0.0002, days=120)}
    res = run_carry(coins, decision_grid(START, "2024-04-20"), always, CarryParams())
    m = metrics(res, CarryParams().start_equity, split="2024-03-01")
    assert m["ann_return"] > 0 and m["max_dd"] <= 0
    assert m["half1_net"] > 0 and m["half2_net"] > 0
    assert m["best_coin"] == "AAAUSDT"


def test_spot_mapping():
    spot = {"PEPEUSDT", "1000SATSUSDT", "BTCUSDT"}
    assert map_spot("1000PEPEUSDT", spot) == "PEPEUSDT"
    assert map_spot("1000SATSUSDT", spot) == "1000SATSUSDT"   # exact name wins
    assert map_spot("BTCUSDT", spot) == "BTCUSDT"
    assert map_spot("XYZUSDT", spot) is None
    assert spot_candidates("1000000MOGUSDT") == ["1000000MOGUSDT", "MOGUSDT"]
