"""Regime-gate replay study (pre-registration: docs/ml/REGIME_GATE_PREREGISTRATION.md).

Runs the Rust replay for every live engine/pair with the ML regime gate ON
(real labels), OFF (no labels) and SHIFTED x100 (the same labels circularly
shifted in time — keeps how often/long the gate blocks, breaks its link to real
market moments). Applies the pre-registered verdict rules.

    python3 scripts/regime_gate_replay.py --labels DIR [--runs 100]

DIR holds <COIN>.json label files from src.ml.regime_labels_backfill.
"""
from __future__ import annotations

import argparse
import json
import random
import re
import subprocess
import tempfile
from datetime import datetime, timezone
from pathlib import Path

REPLAY = "trading-engine-core/target/release/backtest_replay"
CONFIG = "config/strategy.yaml"
SEED = 20261128
OOS = ("2026-08-16", "2026-11-26")          # inclusive days
INFO = ("2025-10-01", "2026-08-15")          # in-sample, information only
RUNS = [("grid", c) for c in ("ETH", "BNB", "DOGE", "XRP")] + [("trend", c) for c in ("BNB", "DOGE", "XRP")]
CAPITAL = {"grid": 40_000.0, "trend": 25_000.0}   # per pair, for the % thresholds
INIT_CASH = 100_000.0                              # replay init_cash = capital.account_usdt


def ms(day: str) -> int:
    return int(datetime.strptime(day, "%Y-%m-%d").replace(tzinfo=timezone.utc).timestamp() * 1000)


def load_labels(d: Path) -> dict[str, list[dict]]:
    out = {}
    for coin in ("ETH", "BNB", "DOGE", "XRP"):
        raw = json.loads((d / f"{coin}.json").read_text())
        (key, entries), = raw.items()
        out[key] = sorted(entries, key=lambda e: e["ts"])
    return out


def window(labels: dict[str, list[dict]], start: str, end: str) -> dict[str, list[dict]]:
    a, b = ms(start), ms(end) + 86_400_000
    return {k: [e for e in v if a <= _ts_ms(e["ts"]) < b] for k, v in labels.items()}


def _ts_ms(t) -> int:
    t = int(t)
    return t // 1000 if t > 10**14 else t


def shifted(labels: dict[str, list[dict]], k: int) -> dict[str, list[dict]]:
    """Circular shift by k positions (hours): label at slot i comes from slot i-k."""
    out = {}
    for key, v in labels.items():
        n = len(v)
        out[key] = [{"ts": v[i]["ts"], "regime": v[(i - k) % n]["regime"],
                     "confidence": v[(i - k) % n]["confidence"]} for i in range(n)]
    return out


def replay(engine: str, coin: str, start: str, end: str, regime_file: str | None) -> dict:
    # Trend persists its open position to data/<SYMBOL>_trend_position.json in the
    # working dir and reloads it on construction — without this, one replay run
    # would inherit the previous run's position (known replay state leak).
    pos_file = Path(f"data/{coin}USDT_trend_position.json")
    if pos_file.exists():
        pos_file.unlink()
    cmd = [REPLAY, f"{coin}USDT", "--engine", engine, "--config", CONFIG, "--start", start, "--end", end]
    if regime_file:
        cmd += ["--regime-file", regime_file]
    out = subprocess.run(cmd, capture_output=True, text=True, check=True).stdout
    def num(name):
        m = re.search(rf"{name}: ([-\d.eE+inf]+)", out)
        return float(m.group(1)) if m else float("nan")
    ret = num("total_return_pct")
    return {"return_pct": ret, "pnl_usd": ret / 100.0 * INIT_CASH,
            "max_dd_pct": num("max_drawdown_pct"), "trades": int(num("total_trades"))}


def write(obj, path: Path) -> str:
    path.write_text(json.dumps(obj))
    return str(path)


def verdict(engine: str, on: list[dict], off: list[dict], p_timing: float, n_pairs: int) -> dict:
    d_pnl = sum(r["pnl_usd"] for r in on) - sum(r["pnl_usd"] for r in off)
    trades = sum(r["trades"] for r in on) + sum(r["trades"] for r in off)
    dd_on = sum(r["max_dd_pct"] for r in on) / n_pairs
    dd_off = sum(r["max_dd_pct"] for r in off) / n_pairs
    band = 0.005 * CAPITAL[engine] * n_pairs
    if trades < 20:
        v = "INCONCLUSIVE"
    elif d_pnl > 0 and p_timing <= 0.10:
        v = "ADDS VALUE (+EV)"
    elif dd_off > 0 and dd_on <= 0.8 * dd_off and d_pnl >= -band:
        v = "RISK BRAKE ONLY"
    elif d_pnl < -band:
        v = "COSTS MONEY"
    else:
        v = "NO MATERIAL EFFECT"
    signs = [(a["pnl_usd"] - b["pnl_usd"]) for a, b in zip(on, off)]
    same = sum(1 for s in signs if (s > 0) == (d_pnl > 0) and s != 0)
    mixed = same < n_pairs / 2
    return {"verdict": v + (" (mixed across pairs)" if mixed else ""), "delta_pnl_usd": d_pnl,
            "band_usd": band, "trades_on_plus_off": trades, "mean_dd_on": dd_on, "mean_dd_off": dd_off,
            "timing_p": p_timing}


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--labels", required=True)
    ap.add_argument("--runs", type=int, default=100)
    ap.add_argument("--out", default="docs/ml/REGIME_GATE_RESULT.json")
    args = ap.parse_args()
    labels = load_labels(Path(args.labels))
    tmp = Path(tempfile.mkdtemp(prefix="regime_gate_"))
    res = {"preregistration": "docs/ml/REGIME_GATE_PREREGISTRATION.md", "oos": OOS, "info": INFO,
           "seed": SEED, "shift_runs": args.runs, "engines": {}, "info_period": {}}

    oos_labels = window(labels, *OOS)
    n_slots = min(len(v) for v in oos_labels.values())
    res["oos_label_counts"] = {k: len(v) for k, v in oos_labels.items()}
    res["oos_label_mix"] = {k: {str(r): sum(1 for e in v if e["regime"] == r) for r in (0, 1, 2)}
                            for k, v in oos_labels.items()}
    on_file = write(oos_labels, tmp / "on.json")
    rng = random.Random(SEED)
    offsets = [rng.randint(168, n_slots - 168) for _ in range(args.runs)]
    shift_files = [write(shifted(oos_labels, k), tmp / f"shift_{i}.json") for i, k in enumerate(offsets)]
    res["offsets_hours"] = offsets

    per = {}
    for engine, coin in RUNS:
        on = replay(engine, coin, *OOS, on_file)
        off = replay(engine, coin, *OOS, None)
        sh = [replay(engine, coin, *OOS, f)["pnl_usd"] for f in shift_files]
        per[(engine, coin)] = (on, off, sh)
        print(f"{engine:5s} {coin:4s} ON {on['pnl_usd']:9.2f} ({on['trades']}t, dd {on['max_dd_pct']:.2f}%)  "
              f"OFF {off['pnl_usd']:9.2f} ({off['trades']}t, dd {off['max_dd_pct']:.2f}%)", flush=True)

    for engine in ("grid", "trend"):
        coins = [c for e, c in RUNS if e == engine]
        on = [per[(engine, c)][0] for c in coins]
        off = [per[(engine, c)][1] for c in coins]
        on_total = sum(r["pnl_usd"] for r in on)
        shifted_totals = [sum(per[(engine, c)][2][j] for c in coins) for j in range(args.runs)]
        p = sum(1 for t in shifted_totals if t >= on_total) / len(shifted_totals)
        v = verdict(engine, on, off, p, len(coins))
        v.update({
            "pairs": {c: {"on": per[(engine, c)][0], "off": per[(engine, c)][1],
                          "shifted_mean_pnl": sum(per[(engine, c)][2]) / args.runs} for c in coins},
            "on_total_pnl": on_total, "off_total_pnl": sum(r["pnl_usd"] for r in off),
            "shifted_total_mean": sum(shifted_totals) / len(shifted_totals),
            "shifted_total_p10_p90": [sorted(shifted_totals)[int(0.1 * len(shifted_totals))],
                                      sorted(shifted_totals)[int(0.9 * len(shifted_totals)) - 1]],
        })
        res["engines"][engine] = v
        print(f"== {engine}: {v['verdict']}  ΔP&L {v['delta_pnl_usd']:+.2f}  timing p {p:.2f}", flush=True)

    info_labels = window(labels, *INFO)
    info_file = write(info_labels, tmp / "info.json")
    for engine, coin in RUNS:
        res["info_period"][f"{engine}_{coin}"] = {"on": replay(engine, coin, *INFO, info_file),
                                                  "off": replay(engine, coin, *INFO, None)}
    Path(args.out).write_text(json.dumps(res, indent=2, default=str))
    print("wrote", args.out)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
