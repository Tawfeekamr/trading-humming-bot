"""Funding-carry book simulation (pre-registration §4–§5).

Long spot + short perp, same quantity: price P&L is zero by assumption, so the
book's equity only moves with funding received/paid and trading costs.
Pure function of its inputs so it can be tested on synthetic data.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from typing import Callable, Mapping, Optional

import numpy as np
import pandas as pd

HOUR = pd.Timedelta(hours=1)


@dataclass(frozen=True)
class CarryParams:
    start_equity: float = 10_000.0
    max_positions: int = 5
    entry_trail: float = 0.00010      # 0.010% per 8h
    exit_trail: float = 0.00003       # 0.003% per 8h
    trail_days: int = 7
    min_prints: int = 15
    margin_ratio: float = 0.5         # perp margin per $ notional (2x)
    reset_up: float = 0.25            # hedge reset when 1h high >= entry * 1.25
    spot_fill_bps: float = 10 + 8     # fee + slippage
    perp_fill_bps: float = 5 + 8
    basis_haircut_bps: float = 10     # per round trip, charged on exit

    @property
    def entry_cost(self) -> float:
        return (self.spot_fill_bps + self.perp_fill_bps) / 1e4

    @property
    def exit_cost(self) -> float:
        return (self.spot_fill_bps + self.perp_fill_bps + self.basis_haircut_bps) / 1e4


@dataclass
class CoinData:
    """Funding prints and 1h perp bars for one coin."""
    f_time: np.ndarray            # int64 ns, sorted
    f_rate: np.ndarray            # rate actually paid at the print
    f_f8: np.ndarray              # rate on an 8h basis (ranking only)
    b_open: np.ndarray            # int64 ns bar open times, sorted
    b_high: np.ndarray
    b_close: np.ndarray

    @classmethod
    def from_frames(cls, funding: pd.DataFrame, bars: pd.DataFrame) -> "CoinData":
        f = funding.sort_values("time")
        b = bars.sort_index()
        return cls(
            f_time=f["time"].to_numpy(dtype="datetime64[ns]").astype("int64"),
            f_rate=f["rate"].to_numpy(dtype=float),
            f_f8=f["f8"].to_numpy(dtype=float),
            b_open=b.index.to_numpy(dtype="datetime64[ns]").astype("int64"),
            b_high=b["high"].to_numpy(dtype=float),
            b_close=b["close"].to_numpy(dtype=float),
        )

    def close_at(self, t_ns: int) -> Optional[float]:
        """Close of the bar that ends at (or most recently before) t: open <= t - 1h."""
        i = np.searchsorted(self.b_open, t_ns - HOUR.value, side="right") - 1
        if i < 0 or self.b_open[i] < t_ns - 48 * HOUR.value:   # stale > 2 days → no price
            return None
        return float(self.b_close[i])

    def trail(self, t_ns: int, days: int) -> tuple[float, int, float]:
        """(mean f8 over (t - days, t], number of prints, latest f8 <= t)."""
        hi = np.searchsorted(self.f_time, t_ns, side="right")
        lo = np.searchsorted(self.f_time, t_ns - days * 24 * HOUR.value, side="right")
        n = hi - lo
        if n <= 0:
            return np.nan, 0, np.nan
        return float(self.f_f8[lo:hi].mean()), int(n), float(self.f_f8[hi - 1])


@dataclass
class Position:
    sym: str
    qty: float
    entry_price: float
    entry_time: int


@dataclass
class CarryResult:
    equity: pd.Series                         # at each decision time
    funding_by_coin: dict = field(default_factory=dict)
    cost_by_coin: dict = field(default_factory=dict)
    resets: int = 0
    round_trips: int = 0
    held_count: Optional[pd.Series] = None


def run_carry(coins: Mapping[str, CoinData], decisions: pd.DatetimeIndex,
              eligible: Callable[[pd.Timestamp, str], bool],
              p: CarryParams = CarryParams(),
              always_hold: Optional[list[str]] = None) -> CarryResult:
    """Simulate the book over `decisions` (8h grid). `eligible(t, sym)` = universe + spot.

    always_hold: baseline mode — hold exactly these coins all the time, equal
    weight, no signal exits (positions still close at a hedge reset and re-open).
    """
    equity = p.start_equity
    held: dict[str, Position] = {}
    funding_by: dict[str, float] = {}
    cost_by: dict[str, float] = {}
    eq_rows, held_rows = [], []
    resets = trips = 0
    max_pos = len(always_hold) if always_hold else p.max_positions
    dec_ns = decisions.to_numpy(dtype="datetime64[ns]").astype("int64")

    def close(sym: str, price: float):
        nonlocal equity, trips
        pos = held.pop(sym)
        c = pos.qty * price * p.exit_cost
        equity -= c
        cost_by[sym] = cost_by.get(sym, 0.0) + c
        trips += 1

    for k, t in enumerate(dec_ns):
        ts = decisions[k]
        last = k == len(dec_ns) - 1

        # 1. Exits.
        for sym in list(held):
            cd = coins[sym]
            price = cd.close_at(t)
            if price is None:                      # coin stopped trading: exit at last close
                i = np.searchsorted(cd.b_open, t, side="right") - 1
                close(sym, float(cd.b_close[max(i, 0)]))
                continue
            if last:
                close(sym, price)
                continue
            if always_hold:
                continue
            tr, n, _ = cd.trail(t, p.trail_days)
            if n < p.min_prints or not (tr >= p.exit_trail) or not eligible(ts, sym):
                close(sym, price)

        # 2. Entries.
        if not last and len(held) < max_pos:
            if always_hold:
                ranked = [s for s in always_hold if s not in held and s in coins]
            else:
                cands = []
                for sym, cd in coins.items():
                    if sym in held or not eligible(ts, sym):
                        continue
                    tr, n, latest = cd.trail(t, p.trail_days)
                    if n >= p.min_prints and tr >= p.entry_trail and latest > 0:
                        cands.append((tr, sym))
                ranked = [s for _, s in sorted(cands, reverse=True)]
            for sym in ranked:
                if len(held) >= max_pos:
                    break
                price = coins[sym].close_at(t)
                if price is None or price <= 0:
                    continue
                alloc_used = sum(h.qty * h.entry_price * (1 + p.margin_ratio) for h in held.values())
                slot = min(equity / max_pos, equity - alloc_used)
                if slot <= equity * 0.01:
                    break
                notional = slot / (1 + p.margin_ratio)
                c = notional * p.entry_cost
                equity -= c
                cost_by[sym] = cost_by.get(sym, 0.0) + c
                held[sym] = Position(sym, notional / price, price, t)

        eq_rows.append(equity)
        held_rows.append(len(held))
        if last:
            break

        # 3. Window (t, t_next]: funding prints and hedge-reset check.
        t_next = dec_ns[k + 1]
        for sym in list(held):
            cd, pos = coins[sym], held[sym]
            reset_ns = None
            b_lo = np.searchsorted(cd.b_open, t, side="left")
            b_hi = np.searchsorted(cd.b_open, t_next, side="left")
            if b_hi > b_lo:
                hit = np.nonzero(cd.b_high[b_lo:b_hi] >= pos.entry_price * (1 + p.reset_up))[0]
                if hit.size:
                    reset_ns = int(cd.b_open[b_lo + hit[0]]) + HOUR.value
            f_lo = np.searchsorted(cd.f_time, t, side="right")
            f_hi = np.searchsorted(cd.f_time, t_next, side="right")
            for j in range(f_lo, f_hi):
                pt = int(cd.f_time[j])
                if reset_ns is not None and pt > reset_ns:
                    break
                px = cd.close_at(pt)
                if px is None:
                    continue
                cash = pos.qty * px * cd.f_rate[j]
                equity += cash
                funding_by[sym] = funding_by.get(sym, 0.0) + cash
            if reset_ns is not None:
                close(sym, pos.entry_price * (1 + p.reset_up))
                resets += 1

    return CarryResult(equity=pd.Series(eq_rows, index=decisions[:len(eq_rows)]),
                       funding_by_coin=funding_by, cost_by_coin=cost_by,
                       resets=resets, round_trips=trips,
                       held_count=pd.Series(held_rows, index=decisions[:len(held_rows)]))


def decision_grid(start: str, end: str) -> pd.DatetimeIndex:
    return pd.date_range(pd.Timestamp(start, tz="UTC"), pd.Timestamp(end, tz="UTC"), freq="8h")


def metrics(res: CarryResult, start_equity: float, split: Optional[str] = None) -> dict:
    eq = res.equity
    days = (eq.index[-1] - eq.index[0]).total_seconds() / 86400
    end = float(eq.iloc[-1])
    ann = (end / start_equity) ** (365.25 / days) - 1 if days > 0 else np.nan
    dd = float((eq / eq.cummax() - 1).min())
    q = eq.resample("QE").last()
    q_start = pd.concat([pd.Series([start_equity]), q.iloc[:-1]]).to_numpy()
    q_ret = q.to_numpy() / q_start - 1
    gross = sum(res.funding_by_coin.values())
    costs = sum(res.cost_by_coin.values())
    best = max(res.funding_by_coin, key=res.funding_by_coin.get) if res.funding_by_coin else None
    ex_best_end = end - (res.funding_by_coin.get(best, 0.0) if best else 0.0)
    ann_ex_best = (ex_best_end / start_equity) ** (365.25 / days) - 1 if days > 0 and ex_best_end > 0 else -1.0
    out = {
        "start": str(eq.index[0].date()), "end": str(eq.index[-1].date()),
        "end_equity": round(end, 2), "ann_return": ann, "max_dd": dd,
        "quarters": int(len(q_ret)), "quarters_positive": int((q_ret > 0).sum()),
        "share_quarters_positive": float((q_ret > 0).mean()) if len(q_ret) else np.nan,
        "gross_funding": round(gross, 2), "costs": round(costs, 2),
        "cost_share_of_funding": costs / gross if gross > 0 else np.nan,
        "best_coin": best, "best_coin_funding": round(res.funding_by_coin.get(best, 0.0), 2) if best else 0.0,
        "ann_return_ex_best": ann_ex_best,
        "resets": res.resets, "round_trips": res.round_trips,
        "avg_coins_held": float(res.held_count.mean()) if res.held_count is not None else np.nan,
        "time_in_market": float((res.held_count > 0).mean()) if res.held_count is not None else np.nan,
        "quarterly_returns": {str(i.date()): round(float(r), 5) for i, r in zip(q.index, q_ret)},
    }
    if split:
        s = pd.Timestamp(split, tz="UTC")
        first = eq[eq.index <= s]
        second = eq[eq.index >= s]
        out["half1_net"] = round(float(first.iloc[-1] - start_equity), 2)
        out["half2_net"] = round(float(second.iloc[-1] - second.iloc[0]), 2)
    return out
