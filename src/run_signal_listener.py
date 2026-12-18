"""Signal listener entrypoint — replaces the deleted src/trading_engine/runner.py.
Starts the SignalEngine (Telethon channel listener + DeepSeek parser) which opens
positions in signal_positions.json. The Rust engine manages exits (TP/SL/close).
Also runs the Telegram command handler (poll_once loop) for /pnl_all etc.
"""
import asyncio
import html
import logging
import os
import threading
import time

import yaml
from dotenv import load_dotenv

from src.signals.signal_engine import SignalEngine, combine_alerts

load_dotenv()

logger = logging.getLogger(__name__)


def load_config():
    with open("config/strategy.yaml") as f:
        return yaml.safe_load(f)


# The Rust engine rejects non-reduce-only orders while the symbol's book is
# price-suspect (engine.rs place_api_order bails BEFORE placing anything) —
# which is exactly when channel signals fire, on fast-moving alts. This 502
# body string identifies that class; it is retry-safe because the order was
# never sent to the venue (HYPE/RENDER/ICP buys were lost this way, 2026-09).
_PRICE_SUSPECT_BLOCK = "order blocked: price suspect"
_ORDER_RETRY_DELAY_S = 3.0

_ENGINE_PAIRS = None


def _engine_streams(symbol: str) -> bool:
    """True if the Rust engine streams prices for `symbol` (an enabled entry in
    config `pairs`). The paper book only fills orders for streamed symbols, so a
    signal order for any other coin used to rest in the engine forever (141 such
    ghost orders across 29 coins found 2026-11-28) while the Python position was
    tracked at Gate.io prices anyway."""
    global _ENGINE_PAIRS
    if _ENGINE_PAIRS is None:
        try:
            pairs = load_config().get("pairs") or []
            _ENGINE_PAIRS = {p["symbol"].replace("-", "").upper()
                             for p in pairs if p.get("enabled", True)}
        except Exception as e:
            logger.warning(f"Could not read engine pairs from config: {e}")
            return True   # unknown: fall back to sending the order (old behaviour)
    return symbol.replace("-", "").upper() in _ENGINE_PAIRS


def _signal_order(side, symbol, amount, price=None):
    """Place a signal order via the Rust engine API after checking CapitalManager.

    Returns order_id, or None when the order could not be placed. A price-suspect
    502 is retried once after a short delay (the block clears once the book
    re-verifies); every other failure — dropped engine response, timeout,
    transport — leaves the order's execution state ambiguous and is NOT retried
    (a retry there could double-execute).
    """
    import urllib.error, urllib.request, json

    rust_url = os.environ.get("RUST_ENGINE_URL", "http://localhost:3030")

    # Coins the engine doesn't stream can never fill in its paper book. Simulate
    # them here (the Python position manager already tracks them at Gate.io
    # prices) instead of leaving a ghost order in the engine.
    if not _engine_streams(symbol):
        oid = f"sim_{symbol.replace('-', '_')}_{int(time.time() * 1000)}"
        logger.info(f"Signal {side} simulated (engine does not stream {symbol}): qty={amount} -> {oid}")
        return oid
    # Checked BEFORE the engine capital check: a simulated fill never uses the
    # engine's cash, so free_capital<=0 there only caused misleading
    # "no order ID" failures (Dec 2026 audit). The signal engine's own budget
    # (max_capital_usdt + per-trade risk) still caps these.

    # CapitalManager check for BUY orders. Fails CLOSED: a buy is refused when
    # free capital is zero, the notional can't be valued, or the check itself
    # errors. It used to pass in all three cases, so buys went out even with
    # the book full (free capital $0 during the 2026-11-27 XRP incident).
    if side == "BUY":
        try:
            cap_url = f"{rust_url}/api/v1/capital"
            cap_resp = urllib.request.urlopen(cap_url, timeout=5)
            cap_data = json.loads(cap_resp.read())
            free_cap = float(cap_data.get("free_capital", 0.0))

            est_price = float(price) if price else float(_get_price(symbol) or 0.0)
            req_notional = float(amount) * est_price

            if req_notional <= 0 or req_notional > free_cap:
                logger.warning(
                    f"Signal BUY rejected by CapitalManager: {symbol} notional ${req_notional:.2f}, "
                    f"free capital ${free_cap:.2f}"
                )
                return None
        except Exception as cap_err:
            logger.warning(f"Signal BUY rejected: capital check failed for {symbol}: {cap_err}")
            return None

    url = rust_url + "/api/v1/order"
    attempts = []
    for attempt in (1, 2):
        try:
            body = json.dumps({
                "symbol": symbol.replace("-", ""),
                "side": side,
                "order_type": "Market",
                # signal_engine passes amount as Decimal; json.dumps can't serialize
                # Decimal, which silently broke every live signal buy (prod bug,
                # 2026-06-20). Coerce to float at this JSON boundary.
                "quantity": float(amount),
                "price": None,
                "time_in_force": None,
                "client_order_id": f"sig_{symbol.replace('-','_')}_{int(time.time())}",
                "reduce_only": side == "SELL",
            }).encode()
            req = urllib.request.Request(url, data=body, headers={"Content-Type": "application/json"})
            resp = urllib.request.urlopen(req, timeout=10)
            data = json.loads(resp.read())
            oid = data.get("orderId", "unknown")
            if attempts:
                logger.info(f"Signal {side} placed on retry {attempt}: {symbol} qty={amount} -> {oid}")
            else:
                logger.info(f"Signal {side} placed: {symbol} qty={amount} -> {oid}")
            return oid
        except urllib.error.HTTPError as e:
            # Surface the engine's actual error string — the bare "HTTP Error
            # 502" hid the cause of every failed buy until 2026-10-02.
            detail = ""
            try:
                detail = (json.loads(e.read().decode()) or {}).get("error", "")
            except Exception:
                pass
            attempts.append(f"HTTP {e.code}: {detail or str(e)}")
            if detail != _PRICE_SUSPECT_BLOCK or attempt == 2:
                break
            time.sleep(_ORDER_RETRY_DELAY_S)
        except Exception as e:
            attempts.append(str(e))
            break
    logger.error(f"Signal {side} FAILED for {symbol} after {len(attempts)} attempt(s): {' | '.join(attempts)}")
    return None


def _get_price(symbol):
    """Get current price from Rust engine orderbook."""
    try:
        import urllib.request, json
        sym = symbol.replace("-", "")
        url = os.environ.get("RUST_ENGINE_URL", "http://localhost:3030") + f"/api/v1/orderbook?symbol={sym}&limit=1"
        resp = urllib.request.urlopen(url, timeout=5)
        data = json.loads(resp.read())
        bids = data.get("bids", [])
        asks = data.get("asks", [])
        if bids and asks:
            return (float(bids[0][0]) + float(asks[0][0])) / 2
        elif bids:
            return float(bids[0][0])
    except Exception:
        pass
    return 0.0


def _get_equity():
    """Get total mark-to-market portfolio equity from the Rust engine.

    Used for signal position sizing. The signal container ticks the engine with
    no connector, so without this sizing falls back to the static
    max_capital_usdt regardless of the real account equity. Returns 0 on failure
    — SignalEngine._get_equity then falls back to max_capital_usdt.
    """
    try:
        import urllib.request, json
        url = os.environ.get("RUST_ENGINE_URL", "http://localhost:3030") + "/api/v1/capital"
        resp = urllib.request.urlopen(url, timeout=5)
        data = json.loads(resp.read())
        return float(data.get("total_equity", 0))
    except Exception as e:
        logger.warning("Equity fetch failed: %s", e)
        return 0.0


def _telegram_send(message: str):
    """Push a signal alert to Telegram. Sync POST, mirrors _signal_order.

    Called from SignalEngine._notify for every trade event (entry, TP hits,
    close). Must never raise — a send failure must not crash the signal tick.
    """
    token = os.environ.get("TELEGRAM_BOT_TOKEN", "")
    chat_id = os.environ.get("TELEGRAM_CHAT_ID", "")
    if not token or not chat_id:
        logger.warning("Telegram creds missing — skipping signal alert")
        return
    import urllib.error, urllib.request, json
    url = f"https://api.telegram.org/bot{token}/sendMessage"

    def _post(payload):
        req = urllib.request.Request(url, data=json.dumps(payload).encode(),
                                     headers={"Content-Type": "application/json"})
        urllib.request.urlopen(req, timeout=10)

    # SignalEngine._notify HTML-escapes untrusted text (channel names, LLM
    # output) before it gets here. If Telegram still rejects the HTML (400:
    # "can't parse entities"), resend the same text as plain text rather than
    # losing the alert.
    def _post_retry(payload):
        # One retry on a dropped/reset connection (not on an HTTP error reply):
        # the EC2 -> Telegram path resets a small share of new connections,
        # and a failed send used to lose the alert.
        try:
            _post(payload)
        except urllib.error.HTTPError:
            raise
        except Exception as e:
            logger.warning("Telegram send failed (%s); retrying once", e)
            time.sleep(2)
            _post(payload)

    try:
        _post_retry({"chat_id": chat_id, "text": message, "parse_mode": "HTML"})
    except urllib.error.HTTPError as e:
        if e.code != 400:
            logger.error("Telegram send failed: %s", e)
            return
        logger.warning("Telegram rejected HTML alert (%s); resending as plain text", e)
        try:
            _post({"chat_id": chat_id, "text": html.unescape(message)})
        except Exception as e2:
            logger.error("Telegram plain-text resend failed: %s", e2)
    except Exception as e:
        logger.error("Telegram send failed: %s", e)


def _poll_commands(handler):
    """Background thread: poll Telegram for /commands every second."""
    while True:
        try:
            handler.poll_once()
        except Exception as e:
            logger.error(f"Command poll error: {e}")
        time.sleep(1)


def _flush_alert_batches(engines):
    """End every engine's alert batch and send the merged alert once."""
    sections, send = [], None
    for label, eng in engines:
        if not hasattr(eng, "end_alert_batch"):
            continue
        alerts, detail = eng.end_alert_batch()
        sections.append((label if len(engines) > 1 else "", alerts, detail))
        send = send or getattr(eng, "_telegram_send", None)
    text = combine_alerts(sections)
    if text and send:
        try:
            send(text)  # parts were HTML-escaped by each engine's _notify
        except Exception as e:
            logger.error("Combined signal alert failed: %s", e)


def dispatch_cycle(spot_engine, futures_engine, connector):
    """Run ONE dispatch cycle of the shared signal loop.

    Processes at most one queued message per cycle so a slow DeepSeek call
    (2-5s) never starves position management (SL/TP checks). Multiple queued
    messages are drained one-per-second, interleaved with manage() calls.
    This guarantees position management fires at least every ~5s even under
    heavy signal load. Only the spot engine owns the listener; the futures
    engine is headless.

    A futures-engine error must never kill the spot engine, so the futures
    dispatch is wrapped in try/except + log.
    """
    # Drain at most one message from the spot engine's queue per cycle.
    msg = None
    if spot_engine._listener is not None:
        msg = spot_engine._listener.get_message()

    if msg is not None:
        # Both engines judge the same message; hold their alerts and send ONE
        # combined Telegram message instead of two (Dec 2026: every signal
        # looked like a double rejection, and the two could disagree unseen).
        engines = [("Spot", spot_engine)]
        if futures_engine is not None:
            engines.append(("Futures", futures_engine))
        for _, eng in engines:
            if hasattr(eng, "begin_alert_batch"):
                eng.begin_alert_batch()
        try:
            try:
                spot_engine.process_one(msg, connector)
            except Exception as e:
                logger.error("Spot process_one error (manage still runs): %s", e)
            if futures_engine is not None:
                try:
                    futures_engine.process_one(msg, connector)
                except Exception as e:
                    logger.error("Futures process_one error (spot continues): %s", e)
        finally:
            _flush_alert_batches(engines)

    # Always manage positions — even when a message was just processed. A spot
    # error must not skip futures SL/TP for the cycle (and vice versa).
    try:
        spot_engine.manage(connector)
    except Exception as e:
        logger.error("Spot manage error (futures still managed): %s", e)
    if futures_engine is not None:
        try:
            futures_engine.manage(connector)
        except Exception as e:
            logger.error("Futures manage error (spot continues): %s", e)

def _build_futures_engine(signal_cfg: dict, fc: dict):
    """Build the headless PAPER futures engine, or None if disabled.

    Extracted from main() so the wiring (PaperFuturesConnector, no Binance keys)
    is unit-testable without starting the Telethon listener. Paper-only: Gate.io
    perp pricing, synthetic orders, no real money.
    """
    futures_enabled = (
        os.environ.get("SIGNAL_MODE") == "futures" or fc.get("enabled", False)
    )
    if not futures_enabled:
        return None
    from src.signals.paper_futures_connector import PaperFuturesConnector

    futures_connector = PaperFuturesConnector(default_leverage=fc.get("leverage", 3))
    return SignalEngine(
        config={**signal_cfg, **fc, "allow_shorts": True},
        btc_regime_fn=lambda: ("RANGING", 0.0, 0.0),
        telegram_send_fn=_telegram_send,
        buy_fn=lambda symbol, amount, price, order_type="MARKET": _signal_order("BUY", symbol, amount, price),
        sell_fn=lambda symbol, amount, price, order_type="MARKET": _signal_order("SELL", symbol, amount, price),
        get_price_fn=futures_connector.get_price,
        get_equity_fn=_get_equity,
        own_listener=False,
        state_suffix="_futures",
        futures_mode=True,
        futures_connector=futures_connector,
        leverage=fc.get("leverage", 3),
    )


async def main():
    logging.basicConfig(
        level=getattr(logging, os.environ.get("LOG_LEVEL", "INFO").upper(), logging.INFO),
        format="%(asctime)s [%(levelname)s] %(name)s: %(message)s",
    )
    config = load_config()
    logger.info("Config loaded from config/strategy.yaml")

    # Start Telegram command handler in a background thread
    from types import SimpleNamespace
    from src.notifications.telegram_commands import TelegramCommandHandler

    handler = TelegramCommandHandler(
        journal=None,
        state_machine=SimpleNamespace(),
        circuit_breaker=SimpleNamespace(halted=False),
        position_guard=SimpleNamespace(),
        event_logger=SimpleNamespace(),
        strategy=SimpleNamespace(
            env=os.environ.get("ENV", "testnet"),
            capital_usdt=10000,
            base_asset="CRYPTO",
            grid_manager=SimpleNamespace(capital_usdt=10000),
            _base_capital=10000,
            _trend_statuses={},
            _trend_capital=10000,
            pairs={},
            grid_pnl={},
            get_indicators_snapshot=lambda: None,
            _get_usdt_balance=lambda: 0,
            _get_base_balance=lambda: 0,
        ),
    )
    handler.start()
    poll_thread = threading.Thread(target=_poll_commands, args=(handler,), daemon=True)
    poll_thread.start()
    logger.info("Telegram command handler polling started")

    # Start signal listener
    signal_cfg = config.get("signal_copy", {})
    if not signal_cfg.get("enabled", False):
        logger.info("Signal Copy Engine disabled — commands still running")
    else:
        from src.signals.signal_engine import SignalEngine

        # Spot engine OWNS the single Telethon listener. It is always built.
        spot_engine = SignalEngine(
            config=signal_cfg,
            btc_regime_fn=lambda: ("RANGING", 0.0, 0.0),
            telegram_send_fn=_telegram_send,
            buy_fn=lambda symbol, amount, price, order_type="MARKET": _signal_order("BUY", symbol, amount, price),
            sell_fn=lambda symbol, amount, price, order_type="MARKET": _signal_order("SELL", symbol, amount, price),
            get_price_fn=lambda symbol: _get_price(symbol),
            get_equity_fn=_get_equity,
            # own_listener defaults to True, state_suffix defaults to "".
        )

        # Futures engine is HEADLESS and PAPER: own_listener=False, namespaced
        # state, Gate.io perp pricing, synthetic orders, no real money. Built
        # from the config flag alone — no Binance keys required (the testnet
        # path returned -1121 and is retired).
        fc = config.get("signals_futures", {})
        futures_engine = _build_futures_engine(signal_cfg, fc)
        if futures_engine is not None:
            logger.info("Futures Signal Engine built (paper, Gate.io perp, state_suffix=_futures)")
        else:
            logger.info("Futures Signal Engine disabled (futures_enabled=%s) — spot-only",
                        os.environ.get("SIGNAL_MODE") == "futures" or fc.get("enabled", False))

        # Wire the live engines into the Telegram command handler so the
        # control commands (/signal_pause, /signal_resume, /signal_pnl,
        # /signal_inject, /signal_close) can drive the spot engine. Without
        # this they reply 'Signal engine not configured.'
        handler.attach_signal_engines(spot_engine, futures_engine)
        logger.info("Signal engines attached to Telegram command handler")

        # Only the spot engine owns/starts/stops the listener. The futures
        # engine never touches the listener — that's what removes the deploy
        # blocker (a second listener can't authenticate against Telethon).
        spot_engine.start_listener()
        logger.info("Signal Copy Engine started — listening to Telegram channels")

        # Spot orders route through the Rust engine API. The futures engine
        # holds its own connector internally (futures_connector), so the
        # `connector` passed to dispatch_cycle is the spot Rust-API connector:
        # None here means spot buys/sells use _signal_order (Rust HTTP), as
        # today; manage(connector) is connector-aware.
        spot_connector = None
        while True:
            try:
                dispatch_cycle(spot_engine, futures_engine, spot_connector)
            except Exception as e:
                logger.error("Signal dispatch error: %s", e)
            await asyncio.sleep(1)

    # If signal disabled, just keep the command thread alive
    while True:
        await asyncio.sleep(3600)


if __name__ == "__main__":
    asyncio.run(main())
