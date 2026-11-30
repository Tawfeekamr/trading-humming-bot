"""Live bar cache for the scout paper runner (pre-registration v4).

Source: Binance USDT-M public REST (no API key). Bars are cached per symbol at
`<root>/<interval>/<SYMBOL>.pkl` (pandas pickle — the deploy image has no
parquet engine) with the backtest's columns (open_time, open, high, low, close,
volume, quote_volume). `load_bars` returns the same shape as `data.load_bars`,
so the backtest panel code runs on live bars as-is.

Rules:
  * 1h bars: only CLOSED bars are stored (open_time + 1h <= now). A half-built
    bar would change features after the fact.
  * 1d bars: the current (incomplete) day is stored too and overwritten on the
    next refresh. That is safe: the universe uses day D-1 data for day D
    (`universe.py` shifts by one day), and BTC's daily trend for day D only
    applies from D 23:00 (`panel.btc_up_hourly`), by which time it is refreshed.
"""
from __future__ import annotations

import logging
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Iterable, Optional

import pandas as pd
import requests

from .data import KEEP_COLS, is_tradeable_symbol

logger = logging.getLogger(__name__)

FAPI = "https://fapi.binance.com"
HOUR_MS = 3_600_000
DAY_MS = 86_400_000
INTERVAL_MS = {"1h": HOUR_MS, "1d": DAY_MS}


class RateLimited(RuntimeError):
    """Binance said stop (HTTP 429 / 418 ban). The whole run must stop, not retry."""


class BinanceFuturesPublic:
    """Tiny public-REST client, polite to Binance's request-weight limit.

    * Tracks `X-MBX-USED-WEIGHT-1M` and pauses until the next minute when the
      used weight passes `weight_budget` (Binance's limit is 2400/min per IP).
    * HTTP 429/418 → `RateLimited` raised at once (and every later call raises
      until Retry-After has passed). Retrying into a 429 is what earns an IP ban.
    * Network errors / 5xx are retried a few times with backoff.
    """

    def __init__(self, base: str = FAPI, session: Optional[requests.Session] = None,
                 retries: int = 4, pause: float = 1.5, weight_budget: int = 1500):
        self.base = base
        self.s = session or requests.Session()
        self.s.headers["User-Agent"] = "scout-paper/1.0"
        self.retries = retries
        self.pause = pause
        self.weight_budget = weight_budget
        self.blocked_until = 0.0
        self._lock = threading.Lock()

    def _throttle(self, used: Optional[str]) -> None:
        try:
            w = int(used) if used is not None else 0
        except ValueError:
            return
        if w >= self.weight_budget:
            with self._lock:      # one thread sleeps, the others queue behind the lock
                wait = 61.0 - (time.time() % 60.0)
                logger.info("Binance weight %d ≥ %d — pausing %.0fs", w, self.weight_budget, wait)
                time.sleep(wait)

    def _get(self, path: str, params: Optional[dict] = None):
        last = None
        for attempt in range(self.retries):
            if time.time() < self.blocked_until:
                raise RateLimited(f"rate-limited until {time.ctime(self.blocked_until)}")
            with self._lock:      # wait here while another thread is pausing
                pass
            try:
                r = self.s.get(self.base + path, params=params, timeout=20)
            except requests.RequestException as e:
                last = str(e)
                time.sleep(self.pause * (attempt + 1))
                continue
            if r.status_code in (418, 429):
                try:
                    after = float(r.headers.get("Retry-After", 120))
                except ValueError:
                    after = 120.0
                self.blocked_until = time.time() + max(after, 60.0)
                raise RateLimited(f"HTTP {r.status_code} from Binance; backing off {after:.0f}s: "
                                  f"{r.text[:160]}")
            if r.status_code == 200:
                self._throttle(r.headers.get("X-MBX-USED-WEIGHT-1M"))
                return r.json()
            last = f"HTTP {r.status_code}: {r.text[:200]}"
            if r.status_code == 400:      # bad symbol etc. — retrying won't help
                break
            time.sleep(self.pause * (attempt + 1))
        raise RuntimeError(f"GET {path} {params} failed: {last}")

    def perp_symbols(self) -> list[str]:
        info = self._get("/fapi/v1/exchangeInfo")
        return sorted(s["symbol"] for s in info["symbols"]
                      if s.get("contractType") == "PERPETUAL" and s.get("quoteAsset") == "USDT"
                      and s.get("status") == "TRADING" and is_tradeable_symbol(s["symbol"]))

    def klines(self, sym: str, interval: str, start_ms: Optional[int] = None,
               limit: int = 1000) -> pd.DataFrame:
        params = {"symbol": sym, "interval": interval, "limit": limit}
        if start_ms is not None:
            params["startTime"] = int(start_ms)
        return klines_to_frame(self._get("/fapi/v1/klines", params))


def klines_to_frame(rows: list) -> pd.DataFrame:
    if not rows:
        return pd.DataFrame(columns=KEEP_COLS)
    df = pd.DataFrame([r[:8] for r in rows],
                      columns=["open_time", "open", "high", "low", "close", "volume", "close_time",
                               "quote_volume"])
    df = df[KEEP_COLS].copy()
    df["open_time"] = pd.to_datetime(df["open_time"].astype("int64"), unit="ms", utc=True)
    for c in KEEP_COLS[1:]:
        df[c] = df[c].astype("float64")
    return df


def _path(root: Path, interval: str, sym: str) -> Path:
    return root / interval / f"{sym}.pkl"


def read_cache(root: Path, interval: str, sym: str) -> pd.DataFrame:
    p = _path(root, interval, sym)
    return pd.read_pickle(p) if p.exists() else pd.DataFrame(columns=KEEP_COLS)


def merge_write(root: Path, interval: str, sym: str, new: pd.DataFrame) -> pd.DataFrame:
    """Append new bars; a bar fetched again replaces the cached copy (keep='last')."""
    old = read_cache(root, interval, sym)
    frames = [f for f in (old, new) if len(f)]
    if not frames:
        return old
    df = (pd.concat(frames).drop_duplicates("open_time", keep="last")
          .sort_values("open_time").reset_index(drop=True))
    p = _path(root, interval, sym)
    p.parent.mkdir(parents=True, exist_ok=True)
    tmp = p.with_suffix(".tmp")
    df.to_pickle(tmp)
    tmp.replace(p)
    return df


def load_bars(sym: str, interval: str, root: Path) -> pd.DataFrame:
    """Same contract as `data.load_bars`: index = open_time. Missing → FileNotFoundError."""
    p = _path(root, interval, sym)
    if not p.exists():
        raise FileNotFoundError(p)
    return pd.read_pickle(p).set_index("open_time")


def cached_symbols(root: Path, interval: str) -> list[str]:
    d = root / interval
    return sorted(q.stem for q in d.glob("*.pkl")) if d.exists() else []


def closed_only(df: pd.DataFrame, interval: str, now: pd.Timestamp) -> pd.DataFrame:
    if df.empty:
        return df
    end = df["open_time"] + pd.Timedelta(milliseconds=INTERVAL_MS[interval])
    return df[end <= now]


def refresh_symbol(client: BinanceFuturesPublic, root: Path, sym: str, interval: str,
                   start: pd.Timestamp, now: pd.Timestamp) -> int:
    """Fetch bars from the later of `start` and (last cached bar) up to now. Returns rows added."""
    step = INTERVAL_MS[interval]
    old = read_cache(root, interval, sym)
    since = start
    if len(old):
        last = pd.Timestamp(old["open_time"].max())
        # 1d: re-fetch the last cached day (it may have been incomplete)
        since = max(start, last if interval == "1d" else last + pd.Timedelta(milliseconds=step))
    added = []
    cursor = int(since.timestamp() * 1000)
    now_ms = int(now.timestamp() * 1000)
    while cursor < now_ms:
        # Binance weight grows with `limit` (not rows returned): ask only for what's missing.
        need = (now_ms - cursor) // step + 2
        limit = int(min(1000, max(need, 2)))     # >1000 costs weight 10, ≤1000 costs 5
        df = client.klines(sym, interval, start_ms=cursor, limit=limit)
        if df.empty:
            break
        if interval == "1h":
            df = closed_only(df, "1h", now)
        if df.empty:
            break
        added.append(df)
        nxt = int(df["open_time"].max().timestamp() * 1000) + step
        if nxt <= cursor:
            break
        cursor = nxt
        if len(df) < limit:         # reached the present
            break
    if not added:
        return 0
    merge_write(root, interval, sym, pd.concat(added))
    return sum(len(a) for a in added)


def refresh_many(client: BinanceFuturesPublic, root: Path, syms: Iterable[str], interval: str,
                 start: pd.Timestamp, now: pd.Timestamp, workers: int = 4) -> dict[str, str]:
    """Refresh several symbols in parallel. Returns {sym: error} for ordinary failures.
    A rate limit (429/418) cancels the remaining symbols and is re-raised: the
    run stops instead of hammering Binance."""
    errors: dict[str, str] = {}
    stop = threading.Event()

    def one(s):
        if stop.is_set():
            return
        try:
            refresh_symbol(client, root, s, interval, start, now)
        except RateLimited:
            stop.set()
            raise
        except Exception as e:      # one bad symbol must not stop the run
            errors[s] = str(e)[:200]

    with ThreadPoolExecutor(workers) as ex:
        futs = [ex.submit(one, s) for s in list(syms)]
        limited = None
        for f in futs:
            try:
                f.result()
            except RateLimited as e:
                limited = e
    if limited is not None:
        raise limited
    if errors:
        logger.warning("%s refresh: %d symbol(s) failed: %s", interval, len(errors),
                       ", ".join(sorted(errors)[:10]))
    return errors
