import sys
import pathlib

sys.path.insert(0, str(pathlib.Path(__file__).parent))


def test_futures_config_block_present():
    import yaml

    cfg = yaml.safe_load(pathlib.Path("config/strategy.yaml").read_text())
    f = cfg.get("signals_futures", {})
    assert f.get("enabled") is True
    # Only keys the futures engine reads (exchange/testnet/margin_type/pairs/
    # enabled_pairs were never read and were removed, Dec 2026 audit). The
    # venue is the Gate.io-perp paper simulator, wired in _build_futures_engine.
    assert f.get("leverage") == 3
    assert f.get("allow_shorts") is True
    assert f.get("max_positions") == 2
    assert f.get("per_trade_risk_pct") == 1.0
    assert not {"exchange", "testnet", "margin_type", "pairs", "enabled_pairs"} & set(f)
