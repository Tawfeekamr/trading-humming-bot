"""Scout paper forward-test runner (docs/scout/PREREGISTRATION_FORWARD.md).

PAPER ONLY: no exchange keys, no order code. Every hour, shortly after the bar
closes, it:

  1. refreshes Binance USDT-M bars (public REST) into data/scout/bars/
  2. rebuilds the backtest panel from the forward-test start date on those bars
     and runs the SAME code the backtest ran: `build_panel` → `find_setups`
     (breakout, default cell, shorts only) → `run_portfolio` (zone, capacity,
     cooldown, correlation, daily loss, sizing) → `simulate_trade` (exit ladder)
  3. compares the resulting trade list with data/scout/scout_journal.db and
     sends Telegram alerts for new entries, TP hits and exits
  4. applies the kill switch (≥ 30 closed trades and rolling-30 expectancy < 0R,
     or drawdown > 12% of budget → pause; resume is manual)

Because the live trade list is a deterministic replay of closed bars, every
paper trade can be reproduced later by re-running the backtest code on the
same bars (the interim fidelity check). Trades still open are the replay's
`data_end` trades, marked to the last close.

CLI:
    python -m src.scout.runner            # loop forever (container entrypoint)
    python -m src.scout.runner once       # one run now, then exit
    python -m src.scout.runner status     # print book summary
    python -m src.scout.runner pause|resume
"""
from __future__ import annotations

import json
import logging
import os
import sqlite3
import sys
import time
from dataclasses import dataclass, field
from functools import partial
from pathlib import Path
from typing import Callable, Optional

import numpy as np
import pandas as pd

from backtest.scout.panel import BTC, build_panel, find_setups
from backtest.scout.portfolio import Trade, run_portfolio
from . import market_state as ms
from .config import BreakoutParams, CostParams, PortfolioParams
from .features import WARMUP_1H
from .live_data import (BinanceFuturesPublic, cached_symbols, load_bars, refresh_many,
                        refresh_symbol)
from .setups import detect_breakout
from .universe import build_daily_universe

logger = logging.getLogger("scout.runner")

# ── Fixed by PREREGISTRATION_FORWARD.md ──────────────────────────────────
FORWARD_START = os.environ.get("SCOUT_START", "2026-12-01")
SIDE = -1                                   # shorts only
PARAMS = BreakoutParams()                   # default cell rvol_min 2.0, stop_atr 1.5
KILL_MIN_TRADES = 30
KILL_WINDOW = 30
KILL_MAX_DD = 0.12
STALE_HOURS = 2

HOURLY_WARMUP = pd.Timedelta(hours=WARMUP_1H + 168 + 48)   # EMA200(4h) + 168h return + slack
DAILY_WARMUP = pd.Timedelta(days=75)        # 30d volume avg + 30d age + slack
BTC_DAILY_WARMUP = pd.Timedelta(days=420)   # EMA200 on BTC daily

DATA_DIR = Path(os.environ.get("SCOUT_DATA_DIR", "data/scout"))
RUN_DELAY_S = 60                            # after the hour, so Binance has the closed bar


def _iso(ts) -> str:
    return pd.Timestamp(ts).strftime("%Y-%m-%d %H:%M")


# ── Journal ──────────────────────────────────────────────────────────────
SCHEMA = """
CREATE TABLE IF NOT EXISTS trades (
  key TEXT PRIMARY KEY, sym TEXT, side INTEGER, signal_time TEXT, entry_time TEXT,
  entry_fill REAL, stop REAL, tp1 REAL, tp2 REAL, tp3 REAL, qty REAL, risk REAL,
  status TEXT, reason TEXT, exit_time TEXT, pnl REAL, r REAL, tps_hit INTEGER,
  state TEXT, score REAL, first_seen TEXT, updated TEXT, drift INTEGER DEFAULT 0
);
CREATE TABLE IF NOT EXISTS candidates (
  sym TEXT, signal_time TEXT, side INTEGER, close REAL, entry_low REAL, entry_high REAL,
  stop REAL, score REAL, state TEXT, outcome TEXT, first_seen TEXT,
  PRIMARY KEY (sym, signal_time)
);
CREATE TABLE IF NOT EXISTS runs (
  run_time TEXT, last_bar TEXT, state TEXT, universe INTEGER, candidates INTEGER,
  open_trades INTEGER, closed_trades INTEGER, realised REAL, unrealised REAL,
  skips TEXT, errors TEXT, seconds REAL
);
"""


class Journal:
    def __init__(self, path: Path):
        path.parent.mkdir(parents=True, exist_ok=True)
        self.db = sqlite3.connect(str(path))
        self.db.row_factory = sqlite3.Row
        self.db.executescript(SCHEMA)

    def trades(self) -> dict[str, sqlite3.Row]:
        return {r["key"]: r for r in self.db.execute("SELECT * FROM trades")}

    def upsert_trade(self, row: dict) -> None:
        cols = ",".join(row)
        qs = ",".join("?" * len(row))
        upd = ",".join(f"{k}=excluded.{k}" for k in row if k not in ("key", "first_seen"))
        self.db.execute(f"INSERT INTO trades ({cols}) VALUES ({qs}) "
                        f"ON CONFLICT(key) DO UPDATE SET {upd}", list(row.values()))

    def mark_drift(self, key: str) -> None:
        self.db.execute("UPDATE trades SET drift=1 WHERE key=?", (key,))

    def upsert_candidate(self, row: dict) -> None:
        cols = ",".join(row)
        qs = ",".join("?" * len(row))
        self.db.execute(f"INSERT INTO candidates ({cols}) VALUES ({qs}) "
                        f"ON CONFLICT(sym, signal_time) DO UPDATE SET outcome=excluded.outcome",
                        list(row.values()))

    def log_run(self, row: dict) -> None:
        self.db.execute(f"INSERT INTO runs ({','.join(row)}) VALUES ({','.join('?' * len(row))})",
                        list(row.values()))

    def commit(self) -> None:
        self.db.commit()


# ── Persistent runner state (pauses, digest day, daily refresh day) ─────
@dataclass
class RunnerState:
    path: Path
    pauses: list = field(default_factory=list)          # [[start_iso, end_iso|None], ...]
    last_daily_refresh: str = ""
    last_digest: str = ""
    consecutive_failures: int = 0

    @classmethod
    def load(cls, path: Path) -> "RunnerState":
        st = cls(path)
        if path.exists():
            d = json.loads(path.read_text())
            for k in ("pauses", "last_daily_refresh", "last_digest", "consecutive_failures"):
                if k in d:
                    setattr(st, k, d[k])
        return st

    def save(self) -> None:
        self.path.parent.mkdir(parents=True, exist_ok=True)
        d = {k: getattr(self, k) for k in ("pauses", "last_daily_refresh", "last_digest",
                                           "consecutive_failures")}
        tmp = self.path.with_suffix(".tmp")
        tmp.write_text(json.dumps(d, indent=1))
        tmp.replace(self.path)

    @property
    def paused(self) -> bool:
        return bool(self.pauses) and self.pauses[-1][1] is None


def in_pause(times: pd.DatetimeIndex, pauses: list) -> np.ndarray:
    """True where a signal time falls inside a pause window (no new entries while paused)."""
    out = np.zeros(len(times), dtype=bool)
    for a, b in pauses:                      # stored as naive "YYYY-mm-dd HH:MM" UTC strings
        win = np.asarray(times >= pd.Timestamp(a, tz="UTC"))
        if b is not None:
            win &= np.asarray(times < pd.Timestamp(b, tz="UTC"))
        out |= win
    return out


# ── Core: replay the forward period with the backtest code ───────────────
@dataclass
class Book:
    index: pd.DatetimeIndex
    last_idx: int
    trades: list[Trade]
    open_keys: set
    cands: pd.DataFrame
    skips: dict
    state: int
    universe: int


def trade_key(sym: str, entry_time) -> str:
    return f"{sym}|{_iso(entry_time)}"


def is_open(tr: Trade, last_idx: int) -> bool:
    # A replay trade that ran off the end of the data is still open. A few hours
    # of slack covers a coin whose latest bar failed to download this run.
    return tr.reason == "data_end" and tr.exit_idx >= last_idx - 3


def compute_book(daily: dict, hourly_loader: Callable, syms: list[str], start: str, end: str,
                 last_bar: pd.Timestamp, pauses: list,
                 pp: PortfolioParams = PortfolioParams(),
                 costs: CostParams = CostParams()) -> Book:
    p = build_panel(start, end, syms=syms, daily=daily, bars_loader=hourly_loader)
    last_idx = int(p.index.get_loc(last_bar))
    cands = find_setups(p, detect_breakout, {"d": PARAMS}, bars_loader=hourly_loader)["d"]
    if not cands.empty:
        cands = cands[cands["side"] == SIDE]
        cands = cands[cands["t"] <= last_idx]
        if pauses and not cands.empty:
            cands = cands[~in_pause(p.index[cands["t"].to_numpy()], pauses)]
    trades, skips = run_portfolio(cands, p, pp, costs)
    open_keys = {trade_key(t.sym, p.index[t.entry_idx]) for t in trades if is_open(t, last_idx)}
    return Book(p.index, last_idx, trades, open_keys, cands, skips,
                int(p.state[last_idx]), int(p.member.iloc[last_idx].sum()))


def kill_switch(closed: list[Trade], all_trades: list[Trade], budget: float) -> Optional[str]:
    if len(closed) < KILL_MIN_TRADES:
        return None
    recent = sorted(closed, key=lambda t: t.exit_idx)[-KILL_WINDOW:]
    exp = float(np.mean([t.r for t in recent]))
    if exp < 0:
        return f"rolling {KILL_WINDOW}-trade expectancy {exp:+.3f}R < 0"
    legs = sorted(leg for t in all_trades for leg in t.legs)
    eq = np.cumsum([pnl for _, pnl in legs]) if legs else np.zeros(1)
    peak = np.maximum.accumulate(np.concatenate([[0.0], eq]))[1:]
    dd = float(np.max(peak - eq) / budget) if len(eq) else 0.0
    if dd > KILL_MAX_DD:
        return f"drawdown {dd:.1%} > {KILL_MAX_DD:.0%} of budget"
    return None


# ── Messages ─────────────────────────────────────────────────────────────
def _px(x: float) -> str:
    return f"{x:.6g}"


def msg_entry(t: Trade, idx: pd.DatetimeIndex, cand) -> str:
    side = "SHORT" if t.side < 0 else "LONG"
    tps = " / ".join(_px(v) for v in (cand.tp1, cand.tp2, cand.tp3)) if cand is not None else "?"
    return (f"🔭 SCOUT (paper) — opened {side} {t.sym}\n"
            f"Entry {_px(t.entry_fill)} at {_iso(idx[t.entry_idx])} UTC\n"
            f"Stop {_px(t.stop)} · TPs {tps}\n"
            f"Risk ${t.risk:,.0f} · qty {t.qty:.6g} · state {ms.NAMES.get(t.state, t.state)}")


def msg_tp(t: Trade, prev_hit: int) -> str:
    return (f"🔭 SCOUT (paper) — {t.sym} hit TP{t.tps_hit}"
            f"{' (stop moved to entry)' if prev_hit == 0 and t.tps_hit == 1 else ''}")


def msg_exit(t: Trade, idx: pd.DatetimeIndex) -> str:
    icon = "✅" if t.pnl > 0 else "❌"
    return (f"🔭 SCOUT (paper) {icon} closed {t.sym} — {t.reason}\n"
            f"P&L ${t.pnl:+,.2f} ({t.r:+.2f}R) · held {t.exit_idx - t.entry_idx + 1}h · "
            f"exit {_iso(idx[t.exit_idx])} UTC")


def summary(book: Book, budget: float) -> dict:
    closed = [t for t in book.trades if trade_key(t.sym, book.index[t.entry_idx]) not in book.open_keys]
    open_ = [t for t in book.trades if trade_key(t.sym, book.index[t.entry_idx]) in book.open_keys]
    rs = [t.r for t in closed]
    wins = sum(t.pnl for t in closed if t.pnl > 0)
    losses = -sum(t.pnl for t in closed if t.pnl < 0)
    return {
        "closed": len(closed), "open": len(open_),
        "realised": float(sum(t.pnl for t in closed)),
        "unrealised": float(sum(t.pnl for t in open_)),
        "expectancy_r": float(np.mean(rs)) if rs else None,
        "profit_factor": (wins / losses) if losses > 0 else None,
        "win_rate": float(np.mean([t.pnl > 0 for t in closed])) if closed else None,
        "equity": budget + float(sum(t.pnl for t in book.trades)),
    }


def msg_digest(book: Book, s: dict, day: str, closed_today: int, opened_today: int,
               cands_today: int, paused: bool) -> str:
    exp = "n/a" if s["expectancy_r"] is None else f"{s['expectancy_r']:+.3f}R"
    pf = "n/a" if s["profit_factor"] is None else f"{s['profit_factor']:.2f}"
    return (f"🔭 SCOUT (paper) daily — {day}\n"
            f"Market: {ms.NAMES.get(book.state, book.state)} · universe {book.universe} coins"
            f"{' · ⏸ PAUSED' if paused else ''}\n"
            f"Yesterday: {cands_today} setups, {opened_today} opened, {closed_today} closed\n"
            f"Book: {s['closed']} closed / {s['open']} open · realised ${s['realised']:+,.2f} · "
            f"open ${s['unrealised']:+,.2f}\n"
            f"Equity ${s['equity']:,.2f} of $10,000 · expectancy {exp} · PF {pf}\n"
            f"Verdict at 40 closed trades (see PREREGISTRATION_FORWARD.md)")


# ── One run ──────────────────────────────────────────────────────────────
class Runner:
    def __init__(self, data_dir: Path = DATA_DIR, client: Optional[BinanceFuturesPublic] = None,
                 notify: Optional[Callable[[str], None]] = None, start: str = FORWARD_START):
        self.dir = data_dir
        self.bars = data_dir / "bars"
        self.client = client or BinanceFuturesPublic()
        self.notify = notify or (lambda m: logger.info("notify: %s", m))
        self.start = pd.Timestamp(start, tz="UTC")
        self.journal = Journal(data_dir / "scout_journal.db")
        self.state = RunnerState.load(data_dir / "state.json")
        self.pp, self.costs = PortfolioParams(), CostParams()

    def _hourly(self, sym: str, interval: str) -> pd.DataFrame:
        return load_bars(sym, interval, self.bars)

    def refresh(self, now: pd.Timestamp) -> tuple[dict, list[str], dict]:
        today = now.strftime("%Y-%m-%d")
        errors: dict = {}
        # BTC daily every run (its daily trend flips at 23:00 UTC on a fresh daily close)
        refresh_symbol(self.client, self.bars, BTC, "1d", self.start - BTC_DAILY_WARMUP, now)
        if self.state.last_daily_refresh != today or not cached_symbols(self.bars, "1d"):
            syms = self.client.perp_symbols()
            errors.update(refresh_many(self.client, self.bars, syms, "1d",
                                       self.start - DAILY_WARMUP, now))
            self.state.last_daily_refresh = today
        daily = {s: load_bars(s, "1d", self.bars) for s in cached_symbols(self.bars, "1d")}
        U = build_daily_universe(daily)
        win = U.loc[self.start.floor("D"):now.floor("D")]
        syms = sorted(set(win.columns[win.any(axis=0)]) | {BTC})
        errors.update(refresh_many(self.client, self.bars, syms, "1h",
                                   self.start - HOURLY_WARMUP, now))
        return daily, syms, errors

    def run_once(self, now: Optional[pd.Timestamp] = None) -> dict:
        t0 = time.time()
        now = pd.Timestamp.now(tz="UTC") if now is None else now
        last_bar = now.floor("h") - pd.Timedelta(hours=1)     # last CLOSED 1h bar
        if last_bar < self.start:
            logger.info("forward test starts %s — nothing to do yet", self.start)
            return {"skipped": "before_start"}
        daily, syms, errors = self.refresh(now)
        btc = self._hourly(BTC, "1h")
        if btc.empty or btc.index.max() < now - pd.Timedelta(hours=STALE_HOURS):
            msg = f"stale data: last BTC 1h bar {btc.index.max() if len(btc) else None}"
            logger.warning(msg)
            return {"skipped": msg}
        last_bar = min(last_bar, btc.index.max())
        book = compute_book(daily, self._hourly, syms, self.start.strftime("%Y-%m-%d"),
                            now.strftime("%Y-%m-%d"), last_bar, self.state.pauses, self.pp, self.costs)
        events = self.sync_journal(book, now)
        s = summary(book, self.pp.budget)

        closed = [t for t in book.trades
                  if trade_key(t.sym, book.index[t.entry_idx]) not in book.open_keys]
        if not self.state.paused:
            reason = kill_switch(closed, book.trades, self.pp.budget)
            if reason:
                self.state.pauses.append([_iso(book.index[book.last_idx] + pd.Timedelta(hours=1)), None])
                events.append(f"🔭 SCOUT (paper) ⛔ KILL SWITCH — {reason}. New entries paused; "
                              f"open trades run to their exits. Resume needs a manual "
                              f"`python -m src.scout.runner resume`.")
        events += self.maybe_digest(book, s, now)
        for m in events:
            self.notify(m)
        self.journal.log_run({
            "run_time": _iso(now), "last_bar": _iso(last_bar), "state": ms.NAMES.get(book.state),
            "universe": book.universe, "candidates": int(len(book.cands)),
            "open_trades": s["open"], "closed_trades": s["closed"], "realised": s["realised"],
            "unrealised": s["unrealised"], "skips": json.dumps(book.skips),
            "errors": json.dumps(errors)[:2000], "seconds": round(time.time() - t0, 1)})
        self.journal.commit()
        self.state.consecutive_failures = 0
        self.state.save()
        (self.dir / "heartbeat.json").write_text(json.dumps({"last_success": _iso(now), **s}))
        logger.info("run ok: last bar %s, %s, universe %d, %d cands, %d open / %d closed, "
                    "equity $%.2f (%.1fs)", _iso(last_bar), ms.NAMES.get(book.state), book.universe,
                    len(book.cands), s["open"], s["closed"], s["equity"], time.time() - t0)
        return {"summary": s, "events": events}

    def sync_journal(self, book: Book, now: pd.Timestamp) -> list[str]:
        idx = book.index
        known = self.journal.trades()
        seen_now = set()
        events: list[str] = []
        cand_by = {}
        if not book.cands.empty:
            for c in book.cands.itertuples(index=False):
                cand_by[(c.sym, int(c.t))] = c
        for t in book.trades:
            key = trade_key(t.sym, idx[t.entry_idx])
            seen_now.add(key)
            status = "open" if key in book.open_keys else "closed"
            c = cand_by.get((t.sym, t.signal_idx))
            prev = known.get(key)
            row = {
                "key": key, "sym": t.sym, "side": t.side, "signal_time": _iso(idx[t.signal_idx]),
                "entry_time": _iso(idx[t.entry_idx]), "entry_fill": t.entry_fill, "stop": t.stop,
                "tp1": getattr(c, "tp1", None), "tp2": getattr(c, "tp2", None),
                "tp3": getattr(c, "tp3", None), "qty": t.qty, "risk": t.risk, "status": status,
                "reason": None if status == "open" else t.reason,
                "exit_time": None if status == "open" else _iso(idx[t.exit_idx]),
                "pnl": t.pnl, "r": t.r, "tps_hit": t.tps_hit, "state": ms.NAMES.get(t.state),
                "score": t.score, "first_seen": _iso(now), "updated": _iso(now),
            }
            if prev is None:
                events.append(msg_entry(t, idx, c))
                if t.tps_hit:
                    events.append(msg_tp(t, 0))
                if status == "closed":
                    events.append(msg_exit(t, idx))
            else:
                if t.tps_hit > (prev["tps_hit"] or 0) and status == "open":
                    events.append(msg_tp(t, prev["tps_hit"] or 0))
                if prev["status"] == "open" and status == "closed":
                    events.append(msg_exit(t, idx))
                elif prev["status"] == "closed" and status == "closed" and \
                        abs((prev["pnl"] or 0) - t.pnl) > 0.01:
                    logger.warning("closed trade %s changed on replay: pnl %.2f → %.2f",
                                   key, prev["pnl"] or 0, t.pnl)
                    self.journal.mark_drift(key)
            self.journal.upsert_trade(row)
        for key, prev in known.items():
            if key not in seen_now and not prev["drift"]:
                logger.warning("journal trade %s no longer produced by replay", key)
                self.journal.mark_drift(key)
                events.append(f"🔭 SCOUT (paper) ⚠️ replay no longer produces trade {key} "
                              f"(late/missing bar data). Marked as drift in the journal.")
        taken = {(t.sym, t.signal_idx) for t in book.trades}
        if not book.cands.empty:
            for c in book.cands.itertuples(index=False):
                t_ = int(c.t)
                outcome = ("taken" if (c.sym, t_) in taken else
                           "pending" if t_ >= book.last_idx else "skipped")
                self.journal.upsert_candidate({
                    "sym": c.sym, "signal_time": _iso(idx[t_]), "side": int(c.side),
                    "close": float(c.close), "entry_low": float(c.entry_low),
                    "entry_high": float(c.entry_high), "stop": float(c.stop),
                    "score": float(c.score), "state": ms.NAMES.get(int(c.state)),
                    "outcome": outcome, "first_seen": _iso(now)})
        return events

    def maybe_digest(self, book: Book, s: dict, now: pd.Timestamp) -> list[str]:
        today = now.strftime("%Y-%m-%d")
        if self.state.last_digest == today:
            return []
        self.state.last_digest = today
        y0, y1 = now.floor("D") - pd.Timedelta(days=1), now.floor("D")
        if y1 <= self.start:                 # nothing to report before the test starts
            return []
        idx = book.index
        opened = sum(1 for t in book.trades if y0 <= idx[t.entry_idx] < y1)
        closed = sum(1 for t in book.trades
                     if trade_key(t.sym, idx[t.entry_idx]) not in book.open_keys
                     and y0 <= idx[t.exit_idx] < y1)
        ncand = 0 if book.cands.empty else int(
            ((idx[book.cands["t"].to_numpy()] >= y0) & (idx[book.cands["t"].to_numpy()] < y1)).sum())
        return [msg_digest(book, s, y0.strftime("%Y-%m-%d"), closed, opened, ncand, self.state.paused)]

    # ── loop ──
    def loop(self) -> None:  # pragma: no cover - long-running
        logger.info("scout paper runner up; forward test from %s; data in %s", self.start, self.dir)
        self.notify(f"🔭 SCOUT (paper) runner started — short-only breakdowns, $10k paper book, "
                    f"forward test from {self.start:%Y-%m-%d}.")
        while True:
            try:
                self.run_once()
            except Exception as e:
                self.state.consecutive_failures += 1
                self.state.save()
                logger.exception("scout run failed (%d in a row)", self.state.consecutive_failures)
                if self.state.consecutive_failures in (3, 12, 48):
                    self.notify(f"🔭 SCOUT (paper) ⚠️ {self.state.consecutive_failures} runs in a row "
                                f"failed: {str(e)[:300]}")
            now = pd.Timestamp.now(tz="UTC")
            nxt = now.floor("h") + pd.Timedelta(hours=1, seconds=RUN_DELAY_S)
            time.sleep(max(5.0, (nxt - now).total_seconds()))


def telegram_notify(message: str) -> None:
    """Plain-text Telegram send. Never raises (a failed alert must not stop the runner)."""
    import urllib.request
    token = os.environ.get("TELEGRAM_BOT_TOKEN", "")
    chat_id = os.environ.get("TELEGRAM_CHAT_ID", "")
    if not token or not chat_id:
        logger.info("telegram creds missing; alert: %s", message)
        return
    try:
        req = urllib.request.Request(
            f"https://api.telegram.org/bot{token}/sendMessage",
            data=json.dumps({"chat_id": chat_id, "text": message}).encode(),
            headers={"Content-Type": "application/json"})
        urllib.request.urlopen(req, timeout=10)
    except Exception as e:
        logger.warning("telegram send failed: %s", e)


def main(argv: list[str]) -> int:  # pragma: no cover - CLI
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(name)s %(message)s")
    cmd = argv[1] if len(argv) > 1 else "loop"
    r = Runner(notify=telegram_notify)
    if cmd == "loop":
        r.loop()
    elif cmd == "once":
        print(json.dumps(r.run_once(), indent=1, default=str))
    elif cmd == "status":
        hb = r.dir / "heartbeat.json"
        print(hb.read_text() if hb.exists() else "no successful run yet")
        print("paused" if r.state.paused else "active", r.state.pauses)
    elif cmd == "pause":
        if not r.state.paused:
            r.state.pauses.append([_iso(pd.Timestamp.now(tz="UTC").ceil("h")), None])
            r.state.save()
        print("paused")
    elif cmd == "resume":
        if r.state.paused:
            r.state.pauses[-1][1] = _iso(pd.Timestamp.now(tz="UTC").ceil("h"))
            r.state.save()
        print("resumed")
    else:
        print(__doc__)
        return 2
    return 0


if __name__ == "__main__":  # pragma: no cover
    sys.exit(main(sys.argv))
