"""Pusher must not push a regime computed from stale bars; retrain gate decision rules."""
import sys
from pathlib import Path

import pandas as pd

sys.path.insert(0, str(Path(__file__).parent.parent))


def test_last_bar_age_hours():
    from src.ml.regime_pusher import last_bar_age_hours
    idx = pd.date_range("2026-11-30 08:00", periods=3, freq="h", tz="UTC")  # last bar opens 10:00, closes 11:00
    df = pd.DataFrame({"close": [1, 2, 3]}, index=idx)
    now = pd.Timestamp("2026-11-30 14:00", tz="UTC").timestamp()
    assert abs(last_bar_age_hours(df, now) - 3.0) < 1e-9


def test_retrain_gate_decisions():
    sys.path.insert(0, str(Path(__file__).parent.parent / "scripts"))
    from retrain_regime_gate import decide
    assert decide(0.85, 0.85, 3, 3, 3)[0] == "KEEP", "a tie no longer promotes"
    assert decide(0.855, 0.85, 3, 3, 3)[0] == "KEEP", "half a point is below the 1-point margin"
    assert decide(0.87, 0.85, 3, 3, 3)[0] == "PROMOTE"
    assert decide(0.99, None, 3, 0, 3)[0] == "KEEP", "no current model must not auto-promote"
    assert decide(0.90, 0.80, 1, 3, 3)[0] == "KEEP", "collapsed candidate rejected"


def test_gate_keeps_more_accurate_but_worse_calibrated_candidate():
    # Dec 2026 audit: the engine gates on confidence, so calibration matters.
    sys.path.insert(0, str(Path(__file__).parent.parent / "scripts"))
    from retrain_regime_gate import decide
    assert decide(0.90, 0.85, 3, 3, 3, new_brier=0.30, cur_brier=0.20)[0] == "KEEP"
    assert decide(0.90, 0.85, 3, 3, 3, new_brier=0.203, cur_brier=0.20)[0] == "PROMOTE"
    assert decide(0.90, 0.85, 3, 3, 3)[0] == "PROMOTE", "no Brier given: accuracy rule only"


def test_shipped_models_pass_pusher_acceptance():
    import os
    sys.path.insert(0, str(Path(__file__).parent.parent / "scripts"))
    from retrain_regime_gate import pusher_accepts
    path = "models/regime_ETH-USDT_clean.pkl"
    if not os.path.exists(path):
        import pytest
        pytest.skip("no model in checkout")
    assert pusher_accepts(path) == (True, "")
    assert pusher_accepts("models/does-not-exist.pkl")[0] is False
