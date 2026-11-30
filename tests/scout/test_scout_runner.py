"""Scout paper runner: live cache, replay determinism, journal sync, kill switch.

A fake Binance client serves synthetic bars, cut off at the runner's `now`
(including the half-built current bar, like the real API), so no network.
"""
from __future__ import annotations

import json
import sqlite3

import numpy as np
import pandas as pd
import pytest

from backtest.scout.portfolio import Trade
from src.scout import live_data as ld
from src.scout import runner as rn
from src.scout.report import scout_report

START = "2026-03-01"
SYMS = ["BTCUSDT"] + [f"C{i:02d}USDT" for i in range(11)]


def _market(seed: int = 7) -> dict[str, pd.DataFrame]:
    idx = pd.date_range("2025-01-01", "2026-03-20", freq="h", tz="UTC")
    rng = np.random.default_rng(seed)
    out = {}
    for k, s in enumerate(SYMS):
        n = len(idx)
        drift = rng.normal(-0.00005, 0.0002)
        # regime shifts + occasional crash legs so breakdowns actually happen
        shocks = np.where(rng.random(n) < 0.003, rng.normal(-0.03, 0.02, n), 0.0)
        close = 50 * (k + 1) * np.exp(np.cumsum(rng.normal(drift, 0.01, n) + shocks))
        open_ = np.concatenate([[close[0]], close[:-1]])
        high = np.maximum(open_, close) * (1 + rng.uniform(0, 0.006, n))
        low = np.minimum(open_, close) * (1 - rng.uniform(0, 0.006, n))
        vol = rng.lognormal(12, 0.5, n) * np.where(rng.random(n) < 0.02, 6.0, 1.0)
        out[s] = pd.DataFrame({"open": open_, "high": high, "low": low, "close": close,
                               "volume": vol, "quote_volume": vol * close * 50}, index=idx)
    return out


class FakeClient:
    def __init__(self, market):
        self.m = market
        self.now = None
        self.calls = []
        self.daily = {s: df.resample("1D").agg({"open": "first", "high": "max", "low": "min",
                                                "close": "last", "volume": "sum",
                                                "quote_volume": "sum"})
                      for s, df in market.items()}

    def perp_symbols(self):
        return list(SYMS)

    def klines(self, sym, interval, start_ms=None, limit=1500):
        self.calls.append((sym, interval, limit))
        df = self.m[sym] if interval == "1h" else self.daily[sym]
        # the API serves the bar currently forming too (open_time <= now)
        df = df[df.index <= self.now]
        if start_ms is not None:
            df = df[df.index >= pd.Timestamp(start_ms, unit="ms", tz="UTC")]
        df = df.iloc[:limit]
        if interval == "1h" and len(df) and df.index[-1] == self.now.floor("h"):
            last = df.iloc[-1].copy()            # half-built bar: different values than final
            df = df.copy()
            df.iloc[-1] = last * [1, 1.01, 0.99, 1.0, 0.1, 0.1]
        return pd.DataFrame({"open_time": df.index, **{c: df[c].to_numpy() for c in df.columns}})


@pytest.fixture(scope="module")
def market():
    return _market()


def make_runner(tmp_path, market, name="r"):
    c = FakeClient(market)
    msgs = []
    r = rn.Runner(data_dir=tmp_path / name, client=c, notify=msgs.append, start=START)
    return r, c, msgs


def run_at(r, c, ts):
    ts = pd.Timestamp(ts)
    c.now = ts if ts.tzinfo else ts.tz_localize("UTC")
    return r.run_once(now=c.now)


def journal_rows(r):
    con = sqlite3.connect(str(r.dir / "scout_journal.db"))
    rows = con.execute("SELECT key, status, reason, round(pnl, 6), tps_hit, drift FROM trades "
                       "ORDER BY key").fetchall()
    con.close()
    return rows


def test_hourly_cache_stores_closed_bars_only(tmp_path, market):
    c = FakeClient(market)
    c.now = pd.Timestamp("2026-03-05 10:30", tz="UTC")
    ld.refresh_symbol(c, tmp_path, "BTCUSDT", "1h", pd.Timestamp("2026-03-01", tz="UTC"), c.now)
    bars = ld.load_bars("BTCUSDT", "1h", tmp_path)
    assert bars.index.max() == pd.Timestamp("2026-03-05 09:00", tz="UTC")
    pd.testing.assert_frame_equal(bars[["open", "close"]],
                                  market["BTCUSDT"].loc[bars.index, ["open", "close"]],
                                  check_freq=False)
    # incremental: asks only for what is missing (Binance weight grows with `limit`)
    c.calls.clear()
    c.now = pd.Timestamp("2026-03-05 12:01", tz="UTC")
    ld.refresh_symbol(c, tmp_path, "BTCUSDT", "1h", pd.Timestamp("2026-03-01", tz="UTC"), c.now)
    assert c.calls and all(lim <= 10 for _, _, lim in c.calls)
    assert ld.load_bars("BTCUSDT", "1h", tmp_path).index.max() == pd.Timestamp("2026-03-05 11:00", tz="UTC")


def test_before_start_does_nothing(tmp_path, market):
    r, c, msgs = make_runner(tmp_path, market)
    assert run_at(r, c, "2026-02-28 12:01") == {"skipped": "before_start"}
    assert msgs == []


def test_incremental_runs_match_one_shot_replay(tmp_path, market):
    """Hour-by-hour (here: every 7h) live runs must end with exactly the trades a
    single run at the end produces — no lookahead, no dependence on run timing."""
    inc, ci, msgs = make_runner(tmp_path, market, "inc")
    t = pd.Timestamp("2026-03-01 01:01", tz="UTC")
    end = pd.Timestamp("2026-03-18 00:01", tz="UTC")
    while t <= end:
        run_at(inc, ci, t)
        t += pd.Timedelta(hours=7)
    run_at(inc, ci, end)
    one, co, _ = make_runner(tmp_path, market, "one")
    run_at(one, co, end)
    a, b = journal_rows(inc), journal_rows(one)
    assert a == b
    assert len(a) >= 2, "synthetic market should produce some short trades"
    assert all(row[5] == 0 for row in a), "no drift"
    # alerts: one entry per trade, one exit per closed trade, no duplicates
    entries = [m for m in msgs if "opened SHORT" in m]
    exits = [m for m in msgs if "✅ closed" in m or "❌ closed" in m]
    assert len(entries) == len(a)
    assert len(exits) == sum(1 for row in a if row[1] == "closed")
    assert all("LONG" not in m for m in msgs)


def test_second_run_same_hour_is_silent(tmp_path, market):
    r, c, msgs = make_runner(tmp_path, market)
    run_at(r, c, "2026-03-15 06:01")
    n = len(msgs)
    out = run_at(r, c, "2026-03-15 06:20")
    assert out["events"] == [] and len(msgs) == n


def test_stale_data_skips(tmp_path, market):
    r, c, msgs = make_runner(tmp_path, market)
    c.now = pd.Timestamp("2026-03-25 00:01", tz="UTC")   # market data ends 2026-03-20
    out = r.run_once(now=c.now)
    assert "stale" in out["skipped"]


def test_report_reads_runner_output(tmp_path, market):
    assert "no successful run" in scout_report(tmp_path / "nothing")
    r, c, _ = make_runner(tmp_path, market)
    run_at(r, c, "2026-03-18 00:01")
    txt = scout_report(r.dir)
    assert "SCOUT" in txt and "Equity $" in txt


def test_in_pause_windows():
    times = pd.date_range("2026-01-01", periods=10, freq="h", tz="UTC")
    pauses = [["2026-01-01 02:00", "2026-01-01 04:00"], ["2026-01-01 07:00", None]]
    assert rn.in_pause(times, pauses).tolist() == [False, False, True, True, False, False, False,
                                                   True, True, True]


def _trade(r, exit_idx, pnl=None):
    risk = 75.0
    return Trade("X", "breakout", -1, exit_idx - 2, exit_idx - 1, exit_idx, "stop", 1.0, 1.1, 1.0,
                 risk, r * risk if pnl is None else pnl, r, 2, 10.0, 1.0, 0, [(exit_idx, r * risk)])


def test_kill_switch():
    assert rn.kill_switch([_trade(-1.0, i) for i in range(29)], [], 10_000) is None
    losing = [_trade(-0.1, i) for i in range(30)]
    assert "expectancy" in rn.kill_switch(losing, losing, 10_000)
    # positive expectancy but a deep drawdown inside it
    mixed = [_trade(-1.0, i) for i in range(17)] + [_trade(3.0, 100 + i) for i in range(13)]
    assert "drawdown" in rn.kill_switch(mixed, mixed, 10_000)
    ok = [_trade(0.5, i) for i in range(30)]
    assert rn.kill_switch(ok, ok, 10_000) is None


def test_kill_switch_pauses_new_entries(tmp_path, market, monkeypatch):
    monkeypatch.setattr(rn, "KILL_MIN_TRADES", 1)
    monkeypatch.setattr(rn, "kill_switch", lambda closed, all_, b: "test trip" if closed else None)
    r, c, msgs = make_runner(tmp_path, market)
    run_at(r, c, "2026-03-18 00:01")
    if not any("✅ closed" in m or "❌ closed" in m for m in msgs):
        pytest.skip("no closed trade in synthetic data")
    assert r.state.paused and any("KILL SWITCH" in m for m in msgs)
    st = json.loads((r.dir / "state.json").read_text())
    assert st["pauses"][-1][1] is None


# ── Binance rate-limit politeness ────────────────────────────────────────
class _Resp:
    def __init__(self, status, body=None, headers=None):
        self.status_code, self._body, self.headers = status, body, headers or {}
        self.text = json.dumps(body)

    def json(self):
        return self._body


class _Session:
    def __init__(self, responses):
        self.responses = list(responses)
        self.headers = {}
        self.n = 0

    def get(self, url, params=None, timeout=None):
        self.n += 1
        return self.responses.pop(0)


def test_rate_limit_stops_and_blocks_further_calls(monkeypatch):
    monkeypatch.setattr(ld.time, "sleep", lambda s: None)
    sess = _Session([_Resp(429, {"code": -1003}, {"Retry-After": "90"})])
    c = ld.BinanceFuturesPublic(session=sess)
    with pytest.raises(ld.RateLimited):
        c.klines("BTCUSDT", "1h", limit=5)
    with pytest.raises(ld.RateLimited):          # no new HTTP call while blocked
        c.klines("BTCUSDT", "1h", limit=5)
    assert sess.n == 1


def test_weight_header_pauses_near_limit(monkeypatch):
    slept = []
    monkeypatch.setattr(ld.time, "sleep", slept.append)
    row = [1764460800000, "1", "2", "0.5", "1.5", "10", 1764464399999, "15"]
    sess = _Session([_Resp(200, [row], {"X-MBX-USED-WEIGHT-1M": "100"}),
                     _Resp(200, [row], {"X-MBX-USED-WEIGHT-1M": "1600"})])
    c = ld.BinanceFuturesPublic(session=sess, weight_budget=1500)
    c.klines("BTCUSDT", "1h", limit=5)
    assert slept == []
    c.klines("BTCUSDT", "1h", limit=5)
    assert len(slept) == 1 and 0 < slept[0] <= 61


def test_refresh_many_aborts_on_rate_limit(tmp_path):
    class Limited:
        n = 0

        def klines(self, *a, **k):
            Limited.n += 1
            raise ld.RateLimited("429")

    with pytest.raises(ld.RateLimited):
        ld.refresh_many(Limited(), tmp_path, [f"S{i}USDT" for i in range(40)], "1h",
                        pd.Timestamp("2026-01-01", tz="UTC"), pd.Timestamp("2026-01-02", tz="UTC"),
                        workers=1)
    assert Limited.n == 1
