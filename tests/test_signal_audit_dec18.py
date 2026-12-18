"""Regression tests for the Dec 18 2026 signal-pipeline audit fixes.

Each test names the failure it guards against. All engines run in a temp
working directory so their data/ files never touch the repo.
"""
import json
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent.parent))

import src.run_signal_listener as rsl  # noqa: E402
import src.signals.signal_engine as se_mod  # noqa: E402
from src.signals.signal_engine import SignalEngine  # noqa: E402
from src.signals.signal_parser import ParsedSignal, SignalAction, SignalConfidence  # noqa: E402
from src.signals.signal_position import SignalPositionManager  # noqa: E402


@pytest.fixture
def engine(monkeypatch, tmp_path):
    monkeypatch.chdir(tmp_path)
    monkeypatch.setattr(SignalEngine, "_refresh_available_pairs", lambda self: None)
    sent = []
    eng = SignalEngine(
        config={"enabled": True, "audit_mode": False, "notify_cooldown_seconds": 0,
                "max_positions": 5},
        btc_regime_fn=lambda: ("RANGING", 0.0, 0.0),
        telegram_send_fn=sent.append,
        buy_fn=lambda **kw: "oid-ok",
    )
    eng._get_equity = lambda conn: 10000.0
    return eng, sent


def _open(eng, symbol="DOGE-USDT", entry=0.10, sl=0.09, tps=(0.11, 0.12, 0.13)):
    return eng._position_mgr.open_position(symbol, entry, 1000.0, sl, list(tps),
                                           "high", "raw", "chan")


class TestZombieGuard:
    """A position whose pair stopped pricing held a slot forever (SPORTFUN)."""

    def test_closes_at_entry_after_no_price_window(self, engine):
        eng, sent = engine
        _open(eng)
        eng._get_current_price = lambda conn, sym: 0.0
        eng._no_price_close_hours = 6
        eng._manage_positions(None)                      # first miss: start the clock
        assert eng._position_mgr.get_position("DOGE-USDT").is_closed is False
        eng._no_price_since["DOGE-USDT"] -= 6 * 3600 + 1
        eng._manage_positions(None)
        pos = eng._position_mgr.get_position("DOGE-USDT")
        assert pos is None or pos.is_closed
        assert any("no live price" in m for m in sent), sent

    def test_price_returning_resets_the_clock(self, engine):
        eng, _ = engine
        _open(eng)
        prices = iter([0.0, 0.10])
        eng._get_current_price = lambda conn, sym: next(prices)
        eng._manage_positions(None)
        assert "DOGE-USDT" in eng._no_price_since
        eng._manage_positions(None)
        assert "DOGE-USDT" not in eng._no_price_since


class TestNoPriceEntry:
    def test_spot_entry_without_price_is_skipped_not_booked(self, engine):
        """It used to assume the zone top and book a phantom position."""
        eng, sent = engine
        buys = []
        eng._buy_fn = lambda **kw: (buys.append(kw), "oid")[1]
        eng._get_current_price = lambda conn, sym: 0.0
        sig = ParsedSignal(action=SignalAction.OPEN_LONG, pair="ZOMBIE-USDT", entry_low=1.0,
                           entry_high=1.02, stop_loss=0.95, take_profits=[1.1, 1.2],
                           confidence=SignalConfidence.HIGH, quality_score=8)
        eng._execute_entry(sig, "chan", None)
        assert buys == []
        assert eng._position_mgr.get_position("ZOMBIE-USDT") is None
        assert any("no live price" in m for m in sent), sent


class TestPause:
    """dispatch_cycle calls process_one/manage, never tick(): pause did nothing."""

    def test_paused_engine_skips_messages_but_still_manages(self, engine):
        eng, _ = engine
        parsed, managed = [], []
        eng._process_message = lambda msg, conn: parsed.append(msg)
        eng._manage_positions = lambda conn: managed.append(1)
        eng.pause()
        eng.process_one({"text": "BUY X", "channel_name": "c"}, None)
        eng.manage(None)
        assert parsed == [] and managed == [1]
        eng.resume()
        eng.process_one({"text": "BUY X", "channel_name": "c"}, None)
        assert len(parsed) == 1


class TestUpdateSlNeverLoosens:
    def _update(self, eng, new_sl):
        sig = ParsedSignal(action=SignalAction.UPDATE_SL, pair="DOGE-USDT", stop_loss=new_sl,
                           confidence=SignalConfidence.HIGH)
        eng._handle_update_sl(sig, "chan", None)
        return eng._position_mgr.get_position("DOGE-USDT").stop_loss

    def test_looser_stop_rejected_tighter_accepted(self, engine):
        eng, _ = engine
        _open(eng)
        eng._position_mgr.update_stop_loss("DOGE-USDT", 0.11)   # e.g. at TP1 after TP2
        eng._get_current_price = lambda conn, sym: 0.12
        assert self._update(eng, 0.10) == 0.11, "'move SL to entry' must not give back profit"
        assert self._update(eng, 0.115) == 0.115


class TestPositionsFileRobust:
    def test_one_bad_entry_does_not_drop_the_rest(self, monkeypatch, tmp_path):
        monkeypatch.chdir(tmp_path)
        (tmp_path / "data").mkdir()
        good = {"entry_price": 1.0, "amount": 1.0, "stop_loss": 0.9, "take_profits": [1.1],
                "signal_confidence": "high", "raw_message": "", "channel_name": "c"}
        (tmp_path / "data" / "signal_positions.json").write_text(json.dumps({
            "AAA-USDT": {**good, "rust_only_field": 1},       # unknown field: kept
            "BAD-USDT": {"entry_price": "oops"},               # missing fields: skipped
            "ZZZ-USDT": good,                                   # after the bad one: kept
        }))
        mgr = SignalPositionManager({"max_positions": 5})
        assert mgr.get_position("AAA-USDT") is not None
        assert mgr.get_position("ZZZ-USDT") is not None
        assert mgr.get_position("BAD-USDT") is None


class TestRMultipleUsesOriginalStop:
    def test_initial_stop_kept_after_breakeven_move(self, monkeypatch, tmp_path):
        monkeypatch.chdir(tmp_path)
        mgr = SignalPositionManager({"max_positions": 5})
        mgr.open_position("DOGE-USDT", 0.10, 1000.0, 0.09, [0.11], "high", "r", "c")
        mgr.update_stop_loss("DOGE-USDT", 0.10)                 # SL → breakeven at TP1
        pos = mgr.get_position("DOGE-USDT")
        assert pos.stop_loss == 0.10 and pos.initial_stop_loss == 0.09


class TestSimulatedBuySkipsEngineCapital:
    def test_unstreamed_pair_buy_does_not_need_engine_capital(self, monkeypatch):
        """free_capital<=0 on the Rust book made every simulated buy fail with
        a misleading 'no order ID' alert."""
        monkeypatch.setattr(rsl, "_engine_streams", lambda symbol: False)

        def no_network(*a, **k):
            raise AssertionError("simulated buy must not call the engine")

        monkeypatch.setattr("urllib.request.urlopen", no_network)
        assert rsl._signal_order("BUY", "RENDER-USDT", 10.0, price=1.0).startswith("sim_RENDER_USDT_")


class TestInjectParsesOnce:
    def test_inject_returns_the_executed_parse(self, engine):
        eng, _ = engine
        calls = []

        def parse(text, live_price=None, live_pair=None):
            calls.append(text)
            return ParsedSignal(action=SignalAction.NOT_A_SIGNAL, confidence=SignalConfidence.LOW)

        eng._parser.parse = parse
        sig = eng.inject_signal("hello", None)
        assert len(calls) == 1 and sig.action == SignalAction.NOT_A_SIGNAL
