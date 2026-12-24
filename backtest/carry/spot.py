"""Spot availability per month, from the data.binance.vision spot archive listing
(pre-registration §2). Cached as JSON: {perp_symbol: [spot_symbol, ["YYYY-MM", ...]]}."""
from __future__ import annotations

import json
import logging
import re
import time
from pathlib import Path
from typing import Iterable, Optional

from src.scout.data import _s3_list

logger = logging.getLogger(__name__)

SPOT_PREFIX = "data/spot/monthly/klines/"
CACHE = Path("backtest/data_cache/carry/spot_months.json")
_SCALE_PREFIXES = ("1000000", "1000")


def spot_candidates(perp: str) -> list[str]:
    """Spot names to try for a perp symbol: exact first, then without 1000/1000000."""
    out = [perp]
    for p in _SCALE_PREFIXES:
        if perp.startswith(p) and len(perp) > len(p) + 4:
            out.append(perp[len(p):])
            break
    return out


def map_spot(perp: str, spot_symbols: set[str]) -> Optional[str]:
    for c in spot_candidates(perp):
        if c in spot_symbols:
            return c
    return None


def list_spot_symbols() -> set[str]:
    return {p[len(SPOT_PREFIX):].strip("/") for p in _s3_list(SPOT_PREFIX, "/")}


def spot_months(spot_sym: str) -> list[str]:
    keys = _s3_list(f"{SPOT_PREFIX}{spot_sym}/1d/", None)
    months = sorted({m.group(1) for k in keys if (m := re.search(r"-(\d{4}-\d{2})\.zip$", k))})
    return months


def build_spot_map(perps: Iterable[str], cache: Path = CACHE) -> dict[str, tuple[Optional[str], set[str]]]:
    data: dict = json.loads(cache.read_text()) if cache.exists() else {}
    todo = [p for p in perps if p not in data]
    if todo:
        syms = list_spot_symbols()
        for i, p in enumerate(todo):
            s = map_spot(p, syms)
            data[p] = [s, spot_months(s) if s else []]
            if i % 25 == 0:
                logger.info("spot listing %d/%d", i, len(todo))
                cache.parent.mkdir(parents=True, exist_ok=True)
                cache.write_text(json.dumps(data))
            time.sleep(0.05)
        cache.parent.mkdir(parents=True, exist_ok=True)
        cache.write_text(json.dumps(data))
    return {p: (data[p][0], set(data[p][1])) for p in perps if p in data}
