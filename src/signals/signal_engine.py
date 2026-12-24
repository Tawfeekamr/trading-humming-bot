"""
signal_engine.py — Orchestrator for the Signal Copy Trading Engine.

Receives messages from ChannelListener, parses via GLM, validates,
and executes. Supports audit mode (paper trade) for measuring signal quality.
"""

import html
import logging
import os
import threading
import time
import json
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from decimal import Decimal
from enum import Enum
from typing import Optional, Callable

from .channel_listener import ChannelListener, message_key
from .signal_parser import (SignalParser, ParsedSignal, SignalAction, SignalConfidence,
                            _extract_candidate_pair, order_take_profits)
from .futures_math import pnl as side_pnl
from .signal_validator import SignalValidator
from .signal_risk import SignalRiskGuard, LiquidationBufferError
from .signal_position import SignalPositionManager, SignalPosition
from .signal_journal import SignalJournal, SignalTrade
from .unified_trades import estimate_fees, write_trade
from pathlib import Path

logger = logging.getLogger(__name__)

# Default tolerance for a DeepSeek-tuned entry beyond the signal's entry zone.
MAX_TUNED_ENTRY_PCT = 3.0

# Where the engine persists its small state files (seen message keys, daily-loss
# guard). Read at engine construction, so tests can point it at a temp dir.
STATE_DIR = "data"


def entry_chase_reason(side: str, price: float, entry_low: Optional[float],
                       entry_high: Optional[float], take_profits: list,
                       max_pct: float = MAX_TUNED_ENTRY_PCT) -> Optional[str]:
    """Why an entry at `price` would be chasing the move, or None if it is fine.

    Nov 2026 audit: tuned entries bypassed the zone gate and relied on the LLM to
    flag "price already past TP1". 9 of 32 spot entries filled >3% beyond the
    zone, and in 6 the first take-profit was at or past the entry, so the
    "take-profit" booked a loss (UNI: 21% above the zone, -$161). This is the
    deterministic backstop: never enter at/past TP1, never more than `max_pct`
    beyond the zone edge.
    """
    if not price or price <= 0:
        return None
    # TP1 = the NEAREST target for the side, picked by value so a ladder in the
    # wrong order (e.g. a short sorted ascending) cannot pick the farthest one.
    tp1 = None
    if take_profits:
        tp1 = max(take_profits) if side == "short" else min(take_profits)
    if side == "short":
        if tp1 and price <= tp1:
            return f"price {price} already at/below TP1 {tp1}"
        if entry_low and price < entry_low * (1 - max_pct / 100):
            return f"{(1 - price / entry_low) * 100:.1f}% below the entry zone (max {max_pct}%)"
        return None
    if tp1 and price >= tp1:
        return f"price {price} already at/above TP1 {tp1}"
    if entry_high and price > entry_high * (1 + max_pct / 100):
        return f"{(price / entry_high - 1) * 100:.1f}% above the entry zone (max {max_pct}%)"
    return None


def signal_zone(signal) -> tuple:
    """(low, high) of the signal's entry zone AS WRITTEN in the message.

    Prefers original_entry_* (the zone before any LLM tuning) and falls back to
    entry_low/high. Either may be None when the signal has no entry.
    """
    lo = getattr(signal, "original_entry_low", None)
    hi = getattr(signal, "original_entry_high", None)
    if lo is None and hi is None:
        lo, hi = signal.entry_low, signal.entry_high
    lo = lo or hi
    hi = hi or lo
    if lo is not None and hi is not None and lo > hi:
        lo, hi = hi, lo
    return lo, hi


def zone_distance_pct(price: float, low: Optional[float], high: Optional[float]) -> float:
    """How far `price` is outside [low, high], in % of the nearest edge (0 inside)."""
    if not price or price <= 0 or not low or not high:
        return 0.0
    if price > high:
        return (price / high - 1) * 100
    if price < low:
        return (1 - price / low) * 100
    return 0.0


def derive_staleness(signal, live_price: Optional[float], live_pair: Optional[str]) -> Optional[str]:
    """Decide `stale` in code instead of trusting the LLM's flag.

    A signal is stale only when the live price (for the SAME pair) has already
    reached TP1: long at/above TP1, short at/below TP1. Buying then would book
    TP1 at once at a loss. The LLM's arithmetic was wrong in ~5 of 7 Dec 2026
    stale calls (e.g. "0.12305 is past TP1 0.124"), so its flag is a claim the
    code re-checks. When the price is outside the zone but short of TP1, the
    normal zone / chase gate and the validator decide instead.

    Sets signal.stale and signal.stale_reason. Returns a note when an LLM stale
    claim was overruled, else None.
    """
    claimed = bool(getattr(signal, "stale", False))
    signal.stale = False
    signal.stale_reason = ""
    is_short = signal.action == SignalAction.OPEN_SHORT
    tps = order_take_profits("short" if is_short else "long", signal.take_profits)
    if not tps or not live_price or live_price <= 0 or live_pair != signal.pair:
        return "stale claim overruled: no live price to check it" if claimed else None
    tp1 = tps[0]
    if (live_price <= tp1) if is_short else (live_price >= tp1):
        signal.stale = True
        signal.stale_reason = (f"live price {_fmt_price(live_price)} already "
                               f"{'at/below' if is_short else 'at/above'} TP1 {_fmt_price(tp1)}")
        return None
    if claimed:
        return (f"stale claim overruled: live {_fmt_price(live_price)} has not "
                f"reached TP1 {_fmt_price(tp1)}")
    return None


def derive_entry_tuning(signal, live_price: Optional[float], live_pair: Optional[str],
                        max_pct: float = MAX_TUNED_ENTRY_PCT) -> Optional[str]:
    """Re-derive `entry_tuned` in code instead of trusting the LLM's flag.

    The LLM reads untrusted channel text, so a crafted message could make it
    claim entry_tuned=True and bypass the entry-zone gate. A tuned entry is kept
    only when the LLM proposed it AND the code agrees: the live price (for the
    SAME pair) is outside the written zone but within `max_pct` of it. Otherwise
    the entry is restored to the written zone and entry_tuned is False, so the
    normal zone gate decides. Returns a short note when the claim was overruled.
    """
    claimed = bool(getattr(signal, "entry_tuned", False))
    if not claimed:
        return None
    signal.entry_tuned = False
    lo = getattr(signal, "original_entry_low", None)
    hi = getattr(signal, "original_entry_high", None)
    if lo is None and hi is None:
        # The LLM rewrote the entry but did not report the written zone, so
        # the tuning cannot be checked. Do not trade it.
        signal.stale = True
        signal.stale_reason = "tuned entry unverifiable (no original entry zone)"
        return "tuned entry unverifiable (no original zone)"
    lo, hi = signal_zone(signal)
    if live_price and live_price > 0 and live_pair and live_pair == signal.pair:
        dist = zone_distance_pct(live_price, lo, hi)
        if 0 < dist <= max_pct:
            signal.entry_low = signal.entry_high = live_price
            signal.entry_tuned = True
            return None
        note = (f"tuning rejected: live {live_price} is "
                f"{'inside' if dist == 0 else f'{dist:.1f}% outside'} the zone {lo}-{hi}")
    else:
        note = "tuning rejected: no live price for this pair"
    signal.entry_low, signal.entry_high = lo, hi
    return note


def exit_label(reason: str, pos, futures_mode: bool = False) -> str:
    """Name the exit by what actually happened.

    After TP1 the stop moves to the entry price (break-even); on spot, after TP2
    it moves up to TP1. A stop hit after a take-profit is therefore not a loss-
    cutting stop-loss; 23 profitable exits were mislabelled 'stop_loss'.
    """
    if reason != "stop_loss" or not getattr(pos, "tp1_hit", False):
        return reason
    if getattr(pos, "tp2_hit", False) and not futures_mode:
        return "trailing_stop"
    return "breakeven_stop"

# Offload decision-state capture (kline fetch + ML compute) so it never blocks the
# signal tick (position monitoring / message processing). Single worker serializes
# captures — they share _peak_equity / _kline_cache. (#1 of the concurrency audit.)
_CAPTURE_POOL = ThreadPoolExecutor(max_workers=1, thread_name_prefix="rl-state-capture")


def _fmt_price(value) -> str:
    """Compact price formatting for Telegram alerts.

    Handles both cheap alts and expensive coins without fixed decimals:
    436 -> '436', 0.198 -> '0.198', 469.805 -> '469.805'.
    """
    if value is None:
        return "?"
    try:
        return f"{float(value):.6g}"
    except (TypeError, ValueError):
        return str(value)


def _signal_detail(signal, channel_name: str) -> str:
    """Standard signal-context block appended to rejection / skip alerts.

    Contains untrusted text (channel name, LLM output). It is NOT escaped here:
    SignalEngine._notify HTML-escapes the whole alert once before sending
    (Telegram parse_mode=HTML), so escaping here too would double-escape.
    """
    return (
        f"Entry: {_fmt_price(signal.entry_low)}-{_fmt_price(signal.entry_high)} | "
        f"SL: {_fmt_price(signal.stop_loss)}\n"
        f"TPs: {', '.join(_fmt_price(tp) for tp in signal.take_profits)}\n"
        f"Score: {signal.quality_score}/10 ({signal.confidence.value}) | Channel: {channel_name}"
    )


def _written_detail(signal, channel_name: str) -> str:
    """The signal as the channel wrote it (zone before any tuning, SL before
    auto-tighten), in the _signal_detail layout. Used once per combined
    spot+futures alert, so both engines' decisions refer to the same numbers."""
    lo = getattr(signal, "original_entry_low", None) or signal.entry_low
    hi = getattr(signal, "original_entry_high", None) or signal.entry_high
    return (
        f"Entry: {_fmt_price(lo)}-{_fmt_price(hi)} | SL: {_fmt_price(signal.stop_loss)}\n"
        f"TPs: {', '.join(_fmt_price(tp) for tp in signal.take_profits)}\n"
        f"Score: {signal.quality_score}/10 ({signal.confidence.value}) | Channel: {channel_name}"
    )


# A _signal_detail block always starts with this line prefix; the batch strips
# it from each engine's alert so the combined alert shows the signal once.
_DETAIL_PREFIX = "\nEntry: "


def _strip_detail(message: str) -> str:
    """Remove a trailing _signal_detail block (Entry/TPs/Score lines)."""
    i = message.rfind(_DETAIL_PREFIX)
    if i >= 0 and "\nTPs: " in message[i:] and "Score: " in message[i:]:
        return message[:i]
    return message


def combine_alerts(sections: list[tuple[str, list[str], Optional[str]]]) -> Optional[str]:
    """Merge the alerts several engines raised for ONE channel message.

    sections: (label, html-escaped alerts, html-escaped written detail or None).
    Each alert keeps its own first lines (the decision and its reason) under a
    [label] prefix; the signal detail block is shown once at the end. Returns
    None when no engine raised an alert.
    """
    detail = next((d for _, alerts, d in sections if alerts and d), None)
    lines = []
    for label, alerts, _ in sections:
        for a in alerts:
            body = (_strip_detail(a) if detail else a).strip()
            if body:
                lines.append(f"[{label}] {body}" if label else body)
    if not lines:
        return None
    return "\n".join(lines) + (f"\n{detail}" if detail else "")


from src.data.feature_contract import MARKET_FEATURE_COLS as REGIME_FEATURE_COLS


class SignalEngineState(Enum):
    LISTENING = "LISTENING"
    PAUSED = "PAUSED"
    DISABLED = "DISABLED"


class SignalEngine:
    def __init__(self, config: dict, btc_regime_fn: Callable,
                 telegram_send_fn: Optional[Callable] = None,
                 buy_fn: Optional[Callable] = None,
                 sell_fn: Optional[Callable] = None,
                 get_price_fn: Optional[Callable] = None,
                 get_equity_fn: Optional[Callable] = None,
                 futures_mode: bool = False,
                 futures_connector=None,
                 leverage: int = 3,
                 state_suffix: str = "",
                 own_listener: bool = True):
        self._config = config
        self._get_btc_regime = btc_regime_fn
        self._telegram_send = telegram_send_fn
        # Alert batching (see begin_alert_batch): None = send immediately.
        self._alert_batch: Optional[list] = None
        # One engine is driven by the dispatch loop AND the Telegram command
        # thread (/signal_inject, /signal_close); serialize them so a manual
        # close can't race an SL into two sells, nor an inject a dispatch.
        self._engine_lock = threading.RLock()
        self._last_parsed: Optional[ParsedSignal] = None
        # Zombie guard: when each open position last had no price (see _price_seen).
        self._no_price_since: dict[str, float] = {}
        self._no_price_close_hours = float(config.get("no_price_close_hours", 6))
        self._batch_detail: Optional[str] = None
        self._buy_fn = buy_fn
        self._sell_fn = sell_fn
        self._get_price_fn = get_price_fn
        # Equity source for position sizing (Rust /api/v1/capital in production).
        # run_signal_listener ticks with connector=None, so without this the
        # connector-balance branch is dead and sizing falls back to the static
        # max_capital_usdt regardless of the real portfolio equity.
        self._get_equity_fn = get_equity_fn
        # Futures-mode parallel branch: spot path stays byte-for-byte unchanged.
        self._futures_mode = futures_mode
        self._futures_connector = futures_connector
        # Unified trades table: one row per completed trade (Nov 2026 audit).
        self._unified_engine = "signal_futures" if futures_mode else "signal"
        self._unified_db = Path(config.get("unified_db_path", "data/trades.db"))
        # Taker fee on entry + exit notional. Spot fills pay the Rust paper
        # taker fee; the futures sim used to charge 0, overstating its P&L. It
        # now pays the same configured taker fee (default 5 bps) in the P&L it
        # journals and writes to trades.db.
        self._fee_bps = float(config.get("taker_fee_bps", 5))
        self._max_tuned_entry_pct = float(config.get("max_tuned_entry_pct", MAX_TUNED_ENTRY_PCT))
        self._leverage = leverage
        # Headless mode: when False, no ChannelListener is created and the engine
        # is driven by an external coordinator via process_one/manage.
        self._own_listener = own_listener

        self._enabled = config.get("enabled", False)
        self._audit_mode = config.get("audit_mode", True)
        self._manual_pause = False
        # Per-key notification cooldown: stops a persistent condition (broken buy
        # path, active risk-guard cooldown, saturated positions) from alerting on
        # every incoming signal. Trade events (entry/TP/close) bypass this.
        self._notify_cooldowns: dict[str, float] = {}
        self._notify_cooldown_seconds = float(config.get("notify_cooldown_seconds", 1800))
        # Persisted message_id dedup: a restart must not re-execute old channel
        # signals (the listener's queue file replays consumed messages on restart).
        # Keys are (channel_id, message_id): Telegram ids are only unique per
        # channel. _seen_order keeps processing order so pruning drops the
        # OLDEST keys (pruning an unordered set dropped arbitrary ones).
        self._seen_signal_ids: set[tuple] = set()
        self._seen_order: list[tuple] = []
        # Bare message_ids from the pre-(channel, id) file format. Still
        # honoured (any channel) so an upgrade never replays old signals.
        self._legacy_seen_ids: set[int] = set()
        self._seen_signal_ids_path = f"{STATE_DIR}/seen_signal_ids{state_suffix}.json"
        self._seen_signal_ids_max = 2000
        self._load_seen_signal_ids()
        # Parse failures (DeepSeek down / bad JSON): the message is NOT marked
        # seen; it is retried after a delay, up to parse_max_attempts in total.
        self._parse_attempts: dict[tuple, int] = {}
        self._parse_retry_queue: list[tuple] = []   # (due_time, msg)
        self._parse_max_attempts = int(config.get("parse_max_attempts", 3))
        self._parse_retry_delay = float(config.get("parse_retry_delay_seconds", 30))
        # A channel message older than this is not traded (audit-logged instead).
        self._max_message_age_seconds = float(config.get("max_message_age_hours", 6)) * 3600
        # Phase 2: decision-state capture for offline RL (state at each decision).
        self._peak_equity = 0.0
        self._current_connector = None
        self._kline_cache: dict = {}          # pair -> (fetched_at, klines)
        self._kline_cache_ttl = 60.0
        self._state = SignalEngineState.LISTENING

        # Sub-components
        channel_ids = [int(c.strip()) for c in
                       os.environ.get("SIGNAL_CHANNEL_IDS", "").split(",") if c.strip()]
        if self._own_listener:
            self._listener = ChannelListener(
                api_id=int(os.environ.get("TELEGRAM_API_ID", "0")),
                api_hash=os.environ.get("TELEGRAM_API_HASH", ""),
                channel_ids=channel_ids,
                session_name=config.get("session_name", "signal_listener"),
                max_message_age_seconds=self._max_message_age_seconds,
            )
        else:
            self._listener = None
        self._parser = SignalParser(
            api_key=os.environ.get("DEEPSEEK_API_KEY", ""),
            model=config.get("ai_model", "deepseek-chat"),
        )
        self._validator = SignalValidator(config)
        # Daily-loss guard state persisted per engine (suffix-aware, like
        # signal_positions{suffix}.json) so a restart cannot reset a halt.
        self._risk = SignalRiskGuard(
            config, state_path=Path(config.get(
                "risk_state_path", f"{STATE_DIR}/signal_risk_state{state_suffix}.json")))
        self._position_mgr = SignalPositionManager(config, state_suffix=state_suffix)
        self._journal = SignalJournal(state_suffix=state_suffix)

        # Fetch available Gate.io pairs on init
        self._available_pairs: set[str] = set()
        self._last_pair_refresh = 0
        self._refresh_available_pairs()  # Fetch immediately on startup

        logger.info(f"Signal Engine initialized: "
                     f"enabled={self._enabled}, audit={self._audit_mode}, "
                     f"channels={len(channel_ids)}")

    @property
    def state(self) -> SignalEngineState:
        if not self._enabled:
            return SignalEngineState.DISABLED
        if self._manual_pause:
            return SignalEngineState.PAUSED
        return self._state

    def start_listener(self):
        """Start Telethon listener in background thread."""
        if not self._own_listener:
            return
        if self._enabled:
            self._listener.start()

    def stop_listener(self):
        if not self._own_listener:
            return
        self._listener.stop()

    def process_one(self, msg, connector):
        """Drive a headless engine: route one message through the full pipeline.

        Paused (/signal_pause): new messages are skipped (journaled), while
        manage() keeps running SL/TP on open positions. dispatch_cycle never
        calls tick(), so the pause used to have no effect at all.
        """
        with self._engine_lock:
            if self._manual_pause:
                logger.info(f"Engine paused — message not traded: {str(msg.get('text', ''))[:60]!r}")
                self._journal.log_raw_message(
                    channel_id=msg.get("channel_id", 0), channel_name=msg.get("channel_name", "unknown"),
                    message_id=msg.get("message_id", 0), text=msg.get("text", ""),
                    parsed_action="SKIPPED_PAUSED", parsed_pair="", parse_reasoning="engine paused")
                return None
            return self._process_message(msg, connector)

    def manage(self, connector):
        """Drive a headless engine: run position management once.

        Also re-tries at most one message whose LLM parse failed earlier (each
        engine keeps its own retry queue, so this covers headless engines too).
        """
        with self._engine_lock:
            self._refresh_pairs_if_due()
            if not self._manual_pause:
                self._process_due_parse_retry(connector)
            return self._manage_positions(connector)

    def _process_due_parse_retry(self, connector):
        """Re-run the pipeline for ONE parse-failed message whose delay elapsed."""
        if not self._parse_retry_queue:
            return
        now = time.time()
        for i, (due, msg) in enumerate(self._parse_retry_queue):
            if due <= now:
                del self._parse_retry_queue[i]
                self._process_message(msg, connector)
                return

    def tick(self, connector=None):
        """Called from on_tick(). Processes queued messages and manages positions."""
        if not self._enabled:
            return
        if self._manual_pause:
            # Paused stops new entries only; open positions keep SL/TP.
            if connector:
                with self._engine_lock:
                    self._manage_positions(connector)
            return

        self._refresh_pairs_if_due()

        # Process queued messages (headless engines have no listener to drain)
        if self._listener is not None:
            while True:
                msg = self._listener.get_message()
                if msg is None:
                    break
                self._process_message(msg, connector)
        self._process_due_parse_retry(connector)

        # Manage open positions
        if connector:
            self._manage_positions(connector)

    def get_status(self) -> dict:
        risk_status = self._risk.get_status()
        positions = self._position_mgr.get_open_positions()
        return {
            "state": self.state.value,
            "audit_mode": self._audit_mode,
            "open_positions": len(positions),
            "risk": risk_status,
        }

    def pause(self):
        self._manual_pause = True
        logger.info("Signal engine paused")

    def resume(self):
        self._manual_pause = False
        logger.info("Signal engine resumed")

    def inject_signal(self, text: str, connector) -> ParsedSignal:
        """Manually inject a signal message. Returns the signal as the pipeline
        parsed and acted on it (one LLM call; it used to parse twice, so the
        reply could differ from what executed). Runs under the engine lock: it
        is called from the Telegram command thread."""
        msg = {"text": text, "channel_name": "manual_inject", "channel_id": 0, "message_id": 0}
        with self._engine_lock:
            self._last_parsed = None
            self._process_message(msg, connector)
            return self._last_parsed

    def manual_close(self, symbol: str, connector=None) -> Optional[str]:
        """Manually close a signal position at the current market price.

        Places the exchange sell via ``_execute_close`` (so the broker position
        actually closes — not just the tracker), then records the close at the
        real price so realized_pnl is correct. Previously this reused
        ``entry_price`` (→ ~$0 PnL) and skipped ``_execute_close``, leaving the
        exchange position open while the tracker showed closed.
        """
        with self._engine_lock:
            return self._manual_close_locked(symbol, connector)

    def _manual_close_locked(self, symbol: str, connector=None) -> Optional[str]:
        pos = self._position_mgr.get_position(symbol)
        if not pos or pos.is_closed:
            return None
        conn = connector if connector is not None else self._current_connector
        price = self._get_current_price(conn, symbol)
        if price <= 0:
            # Unpriceable (delisted/unknown pair): nothing can be sold at a real
            # price, so book it at entry in the tracker — the only way to free
            # the slot of a zombie by hand (paper trading).
            pnl = self._position_mgr.close_position(symbol, pos.entry_price, "manual_no_price")
            self._record_close(pos, pos.entry_price, "manual_no_price", pnl)
            self._notify(f"Manually closed {symbol} at entry price (no live price).")
            return "manual" if pnl is not None else None
        if not self._audit_mode and not self._execute_close(pos, price, "manual"):
            logger.warning(f"manual_close {symbol}: exchange sell FAILED — tracker NOT updated")
            return None
        pnl = self._position_mgr.close_position(symbol, price, "manual")
        self._record_close(pos, price, "manual", pnl)
        self._notify(f"[{'AUDIT' if self._audit_mode else 'LIVE'}] Manually closed: {symbol} @ ${price:,.2f}")
        return "manual" if pnl is not None else None

    def _process_message(self, msg: dict, connector):
        """Full pipeline: parse → validate → execute."""
        text = msg["text"]
        channel_name = msg.get("channel_name", "unknown")
        self._current_connector = connector  # for decision-state capture

        # Skip already-processed signals (survives restarts via the persisted set;
        # edits share the original message_id, so always let them through).
        # Keyed on (channel_id, message_id): ids are only unique per channel.
        msg_id = msg.get("message_id", 0)
        key = message_key(msg) if msg_id and not text.startswith("[EDIT]") else None
        if key is not None and self._is_seen(key):
            logger.debug(f"Skipping already-processed signal (msg {key})")
            return

        # Too old to trade (e.g. replayed after a long outage): audit + skip.
        ts = msg.get("timestamp")
        if ts is not None and self._max_message_age_seconds > 0:
            try:
                age = time.time() - float(ts)
            except (TypeError, ValueError):
                age = 0.0
            if age > self._max_message_age_seconds:
                logger.info(f"[{channel_name}] Skipping message {key or msg_id}: "
                            f"{age / 3600:.1f}h old (max {self._max_message_age_seconds / 3600:.1f}h)")
                self._journal.log_raw_message(
                    channel_id=msg.get("channel_id", 0), channel_name=channel_name,
                    message_id=msg_id, text=text, parsed_action="SKIPPED_TOO_OLD",
                    parsed_pair="", parse_reasoning=f"message {age / 3600:.1f}h old")
                if key is not None:
                    self._mark_seen(key)
                return

        # Pre-scan the message for a ticker and fetch its live price so DeepSeek
        # can judge tunability in the SAME parse call (entry-zone salvage).
        # _get_current_price falls back to the Gate.io REST API, so this works
        # even when the listener ticks with connector=None. If the pair is
        # unknown / price unavailable, we parse without a price (today's behavior).
        live_price = None
        live_pair = None
        candidate = _extract_candidate_pair(text, self._available_pairs)
        if candidate:
            try:
                p = self._get_current_price(connector, candidate)
                if p and p > 0:
                    live_price, live_pair = p, candidate
            except Exception as e:
                logger.debug(f"live-price pre-fetch for {candidate} failed: {e}")

        # Parse with GLM (single call — tuning decided here when live_price given)
        signal = self._parser.parse(text, live_price=live_price, live_pair=live_pair)
        self._last_parsed = signal

        # LLM failure: do NOT mark the message seen. Retry it later (bounded),
        # record a PARSE_ERROR row and alert, instead of silently dropping it.
        if getattr(signal, "parse_error", False):
            self._handle_parse_error(msg, key, signal, channel_name)
            return
        if key is not None:
            self._parse_attempts.pop(key, None)
            self._mark_seen(key)

        # Never trust the LLM's entry_tuned flag: re-derive it in code from the
        # written zone and the live price (prompt-injection hardening).
        # Same for stale: decided from the live price vs TP1, not the LLM's flag.
        # Staleness first: derive_entry_tuning may still mark an unverifiable
        # tuning stale afterwards.
        if signal.action in (SignalAction.OPEN_LONG, SignalAction.OPEN_SHORT):
            # The signal as written, shown once in a combined spot+futures alert.
            self._batch_detail = _written_detail(signal, channel_name)
            for note in (derive_staleness(signal, live_price, live_pair),
                         derive_entry_tuning(signal, live_price, live_pair, self._max_tuned_entry_pct)):
                if note:
                    logger.info(f"[{channel_name}] {signal.pair}: {note}")
                    signal.parse_reasoning = f"{signal.parse_reasoning} [{note}]".strip()

        if signal.action == SignalAction.NOT_A_SIGNAL:
            logger.debug(f"[{channel_name}] Not a signal: {signal.parse_reasoning[:60]}")
        else:
            tuned = " (entry tuned)" if signal.entry_tuned else ""
            logger.info(f"[{channel_name}] {signal.action.value} {signal.pair or '?'} "
                        f"| entry={signal.entry_low}-{signal.entry_high}{tuned} "
                        f"| SL={signal.stop_loss} | TPs={signal.take_profits} "
                        f"| score={signal.quality_score}/10")

        # Stale as decided in code above (live price already at TP1).
        if signal.stale:
            why = signal.stale_reason or "price already at TP1"
            logger.info(f"[{channel_name}] Signal stale ({why}): {signal.pair}")
            self._notify_dedupe(
                f"stale:{signal.pair}",
                f"🟡 Signal skipped (stale — {why}): {signal.pair}\n"
                + _signal_detail(signal, channel_name),
            )
            self._log_audit_trade(signal, channel_name, "skipped_stale", 0, "stale_price_past_entry")
            return

        # Log raw message for audit
        self._journal.log_raw_message(
            channel_id=msg.get("channel_id", 0),
            channel_name=channel_name,
            message_id=msg.get("message_id", 0),
            text=text,
            parsed_action=signal.action.value,
            parsed_pair=signal.pair or "",
            parse_reasoning=signal.parse_reasoning,
            quality_score=signal.quality_score,
            quality_reason=signal.quality_reason,
        )

        if signal.action == SignalAction.NOT_A_SIGNAL:
            return

        # Handle CLOSE signals
        if signal.action == SignalAction.CLOSE:
            self._handle_close(signal, channel_name)
            return

        # Handle UPDATE signals
        if signal.action == SignalAction.UPDATE_SL:
            self._handle_update_sl(signal, channel_name, connector)
            return

        if signal.action == SignalAction.OPEN_SHORT:
            if not self._futures_mode:
                return
        elif signal.action != SignalAction.OPEN_LONG:
            return

        # Fill missing stop-loss using ATR-based default
        if signal.stop_loss is None:
            self._fill_default_sl(signal, connector)

        # Validate
        valid, reason = self._validator.validate(signal)
        if not valid:
            logger.info(f"Signal rejected ({channel_name}): {reason}")
            self._notify_dedupe(f"rejected:{signal.pair}", f"🚫 Signal rejected: {signal.pair} — {reason}\n" + _signal_detail(signal, channel_name))
            self._log_audit_trade(signal, channel_name, "rejected", 0, reason)
            return

        # BTC correlation gate
        btc_regime, _, _ = self._get_btc_regime()
        if btc_regime == "DANGER" and self._config.get("use_btc_correlation_gate", True):
            logger.info(f"Signal blocked by BTC DANGER: {signal.pair}")
            self._notify_dedupe("blocked_btc", f"🚫 Signal blocked (BTC DANGER): {signal.pair}\n" + _signal_detail(signal, channel_name))
            self._log_audit_trade(signal, channel_name, "blocked_btc", 0, "btc_danger")
            return

        # Risk checks
        reason = self._risk.block_reason()
        if reason:
            logger.info(f"Signal blocked by risk guard: {signal.pair} — {reason}")
            self._notify_dedupe(
                f"blocked_risk:{signal.pair}",
                f"🚫 Signal blocked (risk guard): {signal.pair}\n"
                f"Reason: {reason}\n" + _signal_detail(signal, channel_name),
            )
            self._log_audit_trade(signal, channel_name, "blocked_risk", 0, "risk_limit")
            return

        # Execute (or simulate in audit mode)
        if self._audit_mode:
            self._simulate_entry(signal, channel_name)
        else:
            self._execute_entry(signal, channel_name, connector)

    def _handle_parse_error(self, msg: dict, key, signal: ParsedSignal, channel_name: str):
        """LLM parse failed: log PARSE_ERROR, alert (deduped), retry later.

        The message stays un-seen until it parses or `parse_max_attempts` is
        used up; then it is marked seen so it cannot loop forever.
        """
        attempts = 1
        if key is not None:
            attempts = self._parse_attempts.get(key, 0) + 1
            self._parse_attempts[key] = attempts
        give_up = key is None or attempts >= self._parse_max_attempts
        self._journal.log_raw_message(
            channel_id=msg.get("channel_id", 0), channel_name=channel_name,
            message_id=msg.get("message_id", 0), text=msg.get("text", ""),
            parsed_action="PARSE_ERROR", parsed_pair="",
            parse_reasoning=f"attempt {attempts}/{self._parse_max_attempts}: {signal.parse_reasoning}"[:500],
        )
        if give_up:
            if key is not None:
                self._parse_attempts.pop(key, None)
                self._mark_seen(key)
            logger.error(f"[{channel_name}] Signal parse failed {attempts}x, giving up: {signal.parse_reasoning}")
            self._notify_dedupe(
                "parse_error_gave_up",
                f"⚠️ Signal parse FAILED {attempts}x, message dropped ({channel_name})\n"
                f"{signal.parse_reasoning[:200]}\nText: {msg.get('text', '')[:200]}",
            )
            return
        logger.warning(f"[{channel_name}] Signal parse failed (attempt {attempts}/"
                       f"{self._parse_max_attempts}), retrying in {self._parse_retry_delay:.0f}s")
        self._parse_retry_queue.append((time.time() + self._parse_retry_delay * attempts, msg))
        self._notify_dedupe(
            "parse_error",
            f"⚠️ Signal parse error (LLM), will retry ({channel_name}): "
            f"{signal.parse_reasoning[:200]}",
        )

    def _handle_update_sl(self, signal: ParsedSignal, channel_name: str, connector):
        """Apply a channel stop-loss update only if it is a sane protective stop.

        The new stop must sit on the protective side of the live price (long:
        below, short: above) and must TIGHTEN the current stop (move it toward
        the price). A looser stop only adds risk, so it is always rejected.
        Rejections are notified (deduped) and audit-logged; accepted updates are
        journaled as UPDATE_SL rows.
        """
        if not signal.pair or not signal.stop_loss:
            return
        new_sl = float(signal.stop_loss)
        pos = self._position_mgr.get_position(signal.pair)
        if not pos:
            logger.info(f"SL update ignored: no open position for {signal.pair}")
            return
        side = getattr(pos, "side", "long")
        price = self._get_current_price(connector, signal.pair)
        reason = None
        if price <= 0:
            reason = "no live price"
        elif side == "short" and new_sl <= price:
            reason = f"short stop {new_sl} is not above price {price}"
        elif side != "short" and new_sl >= price:
            reason = f"long stop {new_sl} is not below price {price}"
        else:
            tightens = (new_sl < pos.stop_loss) if side == "short" else (new_sl > pos.stop_loss)
            if not tightens:
                # Never loosen: after TP2 the stop sits at TP1, and a channel's
                # generic "move SL to entry" would give back locked-in profit
                # (Dec 2026 audit). A looser stop only adds risk.
                reason = (f"stop {new_sl} would loosen the current stop "
                          f"{_fmt_price(pos.stop_loss)}")
        if reason:
            logger.warning(f"SL update rejected for {signal.pair}: {reason}")
            self._notify_dedupe(f"sl_update_rejected:{signal.pair}",
                                f"🚫 SL update rejected: {signal.pair} → {_fmt_price(new_sl)} — {reason}\n"
                                f"Channel: {channel_name}")
            self._log_audit_trade(signal, channel_name, "rejected_update_sl", price, reason)
            return
        old_sl = pos.stop_loss
        self._position_mgr.update_stop_loss(signal.pair, new_sl)
        logger.info(f"Signal SL updated: {signal.pair} {old_sl} → {new_sl}")
        self._log_audit_trade(signal, channel_name, "UPDATE_SL", price, f"sl {old_sl} -> {new_sl}")
        self._notify(f"SL updated by channel: {signal.pair} {_fmt_price(old_sl)} → {_fmt_price(new_sl)}")

    def _simulate_entry(self, signal: ParsedSignal, channel_name: str):
        """Paper trade: log the signal as if we entered."""
        entry = signal.entry_high or signal.entry_low or 0
        if entry <= 0:
            return

        self._position_mgr.open_position(
            symbol=signal.pair,
            entry_price=entry,
            amount=100,  # Simulated amount
            stop_loss=signal.stop_loss or entry * 0.95,
            take_profits=signal.take_profits,
            signal_confidence=signal.confidence.value,
            raw_message=signal.raw_message,
            channel_name=channel_name,
        )
        self._risk.record_trade_opened()

        self._log_audit_trade(signal, channel_name, "OPEN_LONG", entry, "audit_entry")
        self._notify(
            f"[AUDIT] Signal entered: {signal.pair}\n"
            f"Entry: ${entry:,.2f}\n"
            f"SL: ${signal.stop_loss:,.2f}\n"
            f"TPs: {', '.join(f'${tp:,.2f}' for tp in signal.take_profits)}\n"
            f"Channel: {channel_name}"
        )
        logger.info(f"[AUDIT] Signal entered: {signal.pair} @ ${entry:,.2f} from {channel_name}")

    def _execute_entry(self, signal: ParsedSignal, channel_name: str, connector):
        """Place a real spot buy order via the execution adapter (MARKET).

        Order of operations is deliberate: validate duplicate / max-positions
        BEFORE placing any order, so a rejected signal never leaves an untracked
        exchange position. Entry is MARKET at the live fill price, so a non-fill
        can never create a phantom tracked position.
        """
        if self._futures_mode:
            return self._execute_futures_entry(signal, channel_name)
        entry = signal.entry_high or signal.entry_low or 0
        if entry <= 0:
            logger.warning(f"Signal has no valid entry price: {signal.pair}")
            self._notify_dedupe(f"no_entry:{signal.pair}", f"🚫 Signal rejected (no entry price): {signal.pair}\n" + _signal_detail(signal, channel_name))
            return

        # Pre-flight guards — abort before any order is placed
        if self._position_mgr.has_open_position(signal.pair):
            logger.warning(f"Signal skipped — position already open for {signal.pair}")
            self._log_audit_trade(signal, channel_name, "skipped_duplicate", entry, "duplicate_symbol")
            self._notify_dedupe(f"skipped_duplicate:{signal.pair}", f"🚫 Signal skipped (already open): {signal.pair}\n" + _signal_detail(signal, channel_name))
            return
        if len(self._position_mgr.get_open_positions()) >= self._position_mgr.max_positions:
            logger.warning(f"Signal skipped — max positions ({self._position_mgr.max_positions}) reached")
            self._log_audit_trade(signal, channel_name, "skipped_max_positions", entry, "max_positions")
            self._notify_dedupe("skipped_max_positions", f"🚫 Signal skipped (max positions reached): {signal.pair}\n" + _signal_detail(signal, channel_name))
            return

        # Entry-zone gate: only enter while live price is inside the signal's
        # [entry_low, entry_high] zone. Buying above the zone (a stale signal can
        # already be above tp1) means Rust's TP logic instantly "hits" tp1 at a
        # loss and closes the position on arrival.
        #
        # Tuned signals bypass this gate: DeepSeek already shifted the entry to
        # the live price (so entry IS current price) and vetted validity in parse.
        entry_low = signal.entry_low or signal.entry_high or entry
        entry_high = signal.entry_high or signal.entry_low or entry
        current_price = self._get_current_price(connector, signal.pair)
        if current_price <= 0:
            # No price (unknown/delisted pair, feed down). Never assume one: a
            # position opened at a made-up price could never be managed either
            # (_manage_positions skips price<=0), so it would sit open forever.
            logger.info(f"Signal skipped — no live price: {signal.pair}")
            self._notify_dedupe(f"no_price:{signal.pair}",
                                f"🚫 Signal skipped (no live price for {signal.pair} — "
                                f"pair unknown or price feed down)\n"
                                + _signal_detail(signal, channel_name))
            self._log_audit_trade(signal, channel_name, "skipped_no_price", 0, "no_live_price")
            return
        if not signal.entry_tuned:
            if current_price > entry_high:
                logger.info(f"Signal skipped — above entry zone: {signal.pair} "
                            f"zone={entry_low}-{entry_high} now={current_price}")
                self._notify_dedupe(f"above_zone:{signal.pair}",
                                    f"🚫 Signal skipped (above entry zone): {signal.pair} "
                                    f"— zone ${entry_low}-${entry_high}, now ${current_price}\n"
                                    + _signal_detail(signal, channel_name))
                self._log_audit_trade(signal, channel_name, "skipped_above_zone", current_price, "above_entry_zone")
                return
            if current_price < entry_low:
                logger.info(f"Signal skipped — below entry zone: {signal.pair} "
                            f"zone={entry_low}-{entry_high} now={current_price}")
                self._notify_dedupe(f"below_zone:{signal.pair}",
                                    f"🚫 Signal skipped (below entry zone): {signal.pair} "
                                    f"— zone ${entry_low}-${entry_high}, now ${current_price}\n"
                                    + _signal_detail(signal, channel_name))
                self._log_audit_trade(signal, channel_name, "skipped_below_zone", current_price, "below_entry_zone")
                return

        if signal.entry_tuned:
            # Measure the chase against the zone AS WRITTEN (a tuned entry was
            # moved to the parse-time price, so measuring against it is ~0%).
            zone_low, zone_high = signal_zone(signal)
            chase = entry_chase_reason("long", current_price, zone_low, zone_high,
                                       signal.take_profits, self._max_tuned_entry_pct)
            if chase:
                logger.info(f"Signal skipped — tuned entry chases the move: {signal.pair} {chase}")
                self._notify_dedupe(f"chase:{signal.pair}",
                                    f"🚫 Signal skipped (tuned entry chases the move): {signal.pair} — {chase}\n"
                                    + _signal_detail(signal, channel_name))
                self._log_audit_trade(signal, channel_name, "skipped_chase", current_price, chase)
                return

        fill_price = current_price
        equity = self._get_equity(connector)
        logger.info(f"Signal execution: pair={signal.pair} entry_zone={entry_low}-{entry_high} "
                     f"fill_price={fill_price} equity={equity}")

        # Calculate position size from risk guard
        usdt_amount = self._risk.get_budget_for_trade(signal, equity)
        if usdt_amount <= 0:
            logger.warning(f"Signal budget is 0 for {signal.pair} (equity={equity})")
            self._notify_dedupe(f"no_budget:{signal.pair}", f"🚫 Signal skipped (no budget): {signal.pair} (equity=${equity:.0f})\n" + _signal_detail(signal, channel_name))
            return

        if fill_price <= 0:
            return

        amount = round(usdt_amount / fill_price, 6)
        if amount <= 0:
            return

        # Re-check risk guard immediately before placing the order. The initial
        # check in _process_message (line 415) may have been seconds ago due to
        # DeepSeek latency or queue depth; the risk state could have changed
        # (daily limit hit, cooldown expired) in the meantime.
        risk_block = self._risk.block_reason()
        if risk_block:
            logger.info(f"Signal blocked by risk guard (pre-order re-check): {signal.pair} — {risk_block}")
            self._notify_dedupe(
                f"blocked_risk_preorder:{signal.pair}",
                f"🚫 Signal blocked (risk re-check): {signal.pair}\n"
                f"Reason: {risk_block}\n" + _signal_detail(signal, channel_name),
            )
            self._log_audit_trade(signal, channel_name, "blocked_risk_preorder", fill_price, risk_block)
            return

        # Place MARKET buy via strategy callback
        order_id = None
        if self._buy_fn:
            try:
                order_id = self._buy_fn(
                    symbol=signal.pair,
                    amount=Decimal(str(amount)),
                    price=Decimal(str(fill_price)),
                    order_type="MARKET",
                )
            except Exception as e:
                logger.error(f"Signal buy failed for {signal.pair}: {e}")
                self._notify_dedupe(f"buy_error:{signal.pair}", f"🚫 Signal entry FAILED: {signal.pair} — {e}\n" + _signal_detail(signal, channel_name))
                return

        if order_id:
            self._position_mgr.open_position(
                symbol=signal.pair,
                entry_price=fill_price,
                amount=amount,
                stop_loss=signal.stop_loss or fill_price * 0.95,
                take_profits=signal.take_profits,
                signal_confidence=signal.confidence.value,
                raw_message=signal.raw_message,
                channel_name=channel_name,
            )
            self._risk.record_trade_opened()
            self._log_audit_trade(signal, channel_name, "OPEN_LONG", fill_price, "live_entry")
            self._notify(
                f"[LIVE] Signal entered: {signal.pair}\n"
                f"Entry: ${fill_price:,.2f}\n"
                f"Amount: {amount:.6f} (${usdt_amount:.2f})\n"
                f"SL: ${signal.stop_loss:,.2f}\n"
                f"TPs: {', '.join(f'${tp:,.2f}' for tp in signal.take_profits)}\n"
                f"Confidence: {signal.confidence.value}\n"
                f"Channel: {channel_name}"
            )
            logger.info(f"[LIVE] Signal entered: {signal.pair} @ ${fill_price:,.2f} "
                        f"amount={amount:.6f} order={order_id}")
        else:
            logger.warning(f"Signal buy returned no order ID for {signal.pair}")
            self._log_audit_trade(signal, channel_name, "buy_failed", fill_price, "no_order_id")
            self._notify_dedupe(f"no_order_id:{signal.pair}", f"🚫 Signal entry failed (no order ID): {signal.pair}\n" + _signal_detail(signal, channel_name))

    def _execute_futures_entry(self, signal, channel_name):
        """Open a futures long/short via the connector (leverage + ISOLATED margin).

        Mirrors the spot rejection-notify discipline: every abort path (no
        connector, no entry, liquidation-buffer reject, no budget, open error)
        notifies Telegram so the operator sees why a valid signal never traded.
        The risk guard reuses the spot path, but gets the leverage so it can
        raise LiquidationBufferError when SL would only hit after liquidation.
        """
        if not self._futures_connector:
            self._notify_dedupe("no_futures_conn", "🚫 Futures bot has no connector")
            return
        side = "short" if signal.action.value == "OPEN_SHORT" else "long"
        sym = signal.pair or ""
        # TP1 must be the NEAREST target for the side (descending for shorts).
        signal.take_profits = order_take_profits(side, signal.take_profits)
        entry = signal.entry_high or signal.entry_low
        if not entry:
            self._notify_dedupe(f"no_entry:{sym}", f"🚫 Futures reject (no entry): {sym}\n"
                                + _signal_detail(signal, channel_name)); return
        # Pre-flight guards — abort before any leverage/margin/order is placed.
        # Mirrors the spot path: a rejected signal must never leave an untracked
        # leveraged exchange position.
        if self._position_mgr.has_open_position(sym):
            logger.warning(f"Futures signal skipped — position already open for {sym}")
            self._notify_dedupe(f"duplicate:{sym}", f"🚫 Futures skip (already open): {sym}")
            self._log_audit_trade(signal, channel_name, "skipped_duplicate", entry, "duplicate_symbol")
            return
        if len(self._position_mgr.get_open_positions()) >= self._position_mgr.max_positions:
            logger.warning(f"Futures signal skipped — max positions ({self._position_mgr.max_positions}) reached")
            self._notify_dedupe("max_positions", "🚫 Futures skip (max positions reached)")
            self._log_audit_trade(signal, channel_name, "skipped_max_positions", entry, "max_positions")
            return
        # The position is booked at the LIVE price (a paper market fill), not
        # the signal's quoted entry, so P&L reflects where we actually got in.
        live = self._get_current_price(None, sym)
        if not live or live <= 0:
            logger.warning(f"Futures signal skipped — no live price for {sym}")
            self._notify_dedupe(f"no_price:{sym}", f"🚫 Futures skip (no live price): {sym}\n"
                                + _signal_detail(signal, channel_name))
            self._log_audit_trade(signal, channel_name, "skipped_no_price", 0, "no_live_price")
            return
        zone_low, zone_high = signal_zone(signal)
        chase = entry_chase_reason(side, live, zone_low, zone_high,
                                   signal.take_profits, self._max_tuned_entry_pct)
        if chase:
            logger.info(f"Futures signal skipped — entry chases the move: {sym} {chase}")
            self._notify_dedupe(f"chase:{sym}", f"🚫 Futures skip (entry chases the move): {sym} — {chase}\n"
                                + _signal_detail(signal, channel_name))
            self._log_audit_trade(signal, channel_name, "skipped_chase", live, chase)
            return
        # Either side: a fill far from the zone (also AGAINST the signal, which
        # entry_chase_reason does not check) is a different trade than signalled.
        off_zone = zone_distance_pct(live, zone_low, zone_high)
        if off_zone > self._max_tuned_entry_pct:
            reason = (f"live {live} is {off_zone:.1f}% outside the entry zone "
                      f"{zone_low}-{zone_high} (max {self._max_tuned_entry_pct}%)")
            logger.info(f"Futures signal skipped — {sym} {reason}")
            self._notify_dedupe(f"off_zone:{sym}", f"🚫 Futures skip (price off the entry zone): {sym} — {reason}\n"
                                + _signal_detail(signal, channel_name))
            self._log_audit_trade(signal, channel_name, "skipped_off_zone", live, reason)
            return
        try:
            usdt_notional = self._risk.get_budget_for_trade(
                signal, self._get_equity(self._current_connector), leverage=self._leverage)
        except LiquidationBufferError as e:
            self._notify_dedupe(f"liq_block:{sym}",
                f"🚫 Futures reject (liquidation buffer): {sym} — {e}\n"
                + _signal_detail(signal, channel_name))
            self._log_audit_trade(signal, channel_name, "rejected_liquidation", 0, str(e)); return
        qty = usdt_notional / live
        if usdt_notional <= 0 or qty <= 0:
            self._notify_dedupe(f"no_budget:{sym}", f"🚫 Futures skip (no budget): {sym}"); return
        risk_block = self._risk.block_reason()
        if risk_block:
            self._notify_dedupe(
                f"blocked_risk_preorder:{sym}",
                f"🚫 Futures blocked (risk re-check): {sym}\n"
                f"Reason: {risk_block}\n" + _signal_detail(signal, channel_name),
            )
            self._log_audit_trade(signal, channel_name, "blocked_risk_preorder", live, risk_block)
            return
        try:
            self._futures_connector.set_leverage(sym, self._leverage)
            self._futures_connector.set_margin_type(sym, "ISOLATED")
            ack = self._futures_connector.open(sym, side, qty)
        except Exception as e:
            self._notify_dedupe(f"futures_open_err:{sym}",
                f"🚫 Futures open FAILED: {sym} — {e}\n" + _signal_detail(signal, channel_name)); return
        self._position_mgr.open_position(symbol=sym, entry_price=live, amount=qty,
            stop_loss=signal.stop_loss, take_profits=signal.take_profits,
            signal_confidence=signal.confidence.value, raw_message=signal.raw_message,
            channel_name=channel_name, side=side)
        self._risk.record_trade_opened()
        # Journal the open (spot already logs OPEN_LONG). Before this, a futures
        # position existed only in signal_positions_futures.json until it closed.
        # P&L readers and the Rust backfill read CLOSE_* rows only, so this row
        # never counts as a trade or adds P&L.
        self._log_audit_trade(signal, channel_name, f"OPEN_{side.upper()}", live,
                              "futures_entry", quantity=qty)
        self._notify(f"[FUTURES {self._leverage}x] Opened {side.upper()} {sym} "
                     f"~${usdt_notional:.0f} (orderId {ack.get('orderId','?') if isinstance(ack, dict) else '?'})")

    def _price_seen(self, pos, price: float) -> bool:
        """True when `price` is usable. Otherwise track how long the position
        has had no price and, past `no_price_close_hours`, close it in the
        tracker at its entry price with an alert.

        A position whose pair stopped pricing (delisted, renamed, never real)
        can never hit SL or TP, so it used to stay open forever and hold one of
        the max_positions slots (SPORTFUN occupied a futures slot for weeks).
        """
        if price and price > 0:
            self._no_price_since.pop(pos.symbol, None)
            return True
        now = time.time()
        since = self._no_price_since.setdefault(pos.symbol, now)
        if now - since < self._no_price_close_hours * 3600:
            return False
        self._no_price_since.pop(pos.symbol, None)
        pnl = self._position_mgr.close_position(pos.symbol, pos.entry_price, "no_price")
        if pnl is not None:
            self._record_close(pos, pos.entry_price, "no_price", pnl)
            self._notify(f"⚠️ Closed {pos.symbol} at entry price: no live price for "
                         f"{self._no_price_close_hours:g}h (pair delisted or unknown). "
                         f"Booked at entry; check the exchange manually.")
        return False

    def _manage_positions(self, connector):
        """Check all signal positions for SL/TP hits."""
        if self._futures_mode:
            return self._manage_futures_positions(connector)
        for pos in self._position_mgr.get_open_positions():
            current_price = self._get_current_price(connector, pos.symbol)
            if not self._price_seen(pos, current_price):
                continue

            # Stop-loss check
            if current_price <= pos.stop_loss:
                if not self._audit_mode and not self._execute_close(pos, current_price, "stop_loss"):
                    logger.warning(f"SL close FAILED for {pos.symbol} — tracker NOT updated")
                    continue
                pnl = self._position_mgr.close_position(pos.symbol, current_price, "stop_loss")
                self._record_close(pos, current_price, "stop_loss", pnl)
                continue

            # TP1 hit
            if not pos.tp1_hit and len(pos.take_profits) >= 1 and current_price >= pos.take_profits[0]:
                tp1_slice = pos.remaining_amount * pos.tp1_close_pct
                if not self._audit_mode and not self._execute_close(pos, pos.take_profits[0], "tp1", amount=tp1_slice):
                    logger.warning(f"TP1 close FAILED for {pos.symbol} — tracker NOT updated")
                    continue
                _, tp1_pnl = self._position_mgr.partial_close(pos.symbol, pos.tp1_close_pct, pos.take_profits[0], "tp1")
                self._risk.record_trade_closed(tp1_pnl)
                self._position_mgr.update_stop_loss(pos.symbol, pos.entry_price)
                self._notify(f"[{'AUDIT' if self._audit_mode else 'LIVE'}] TP1 hit: {pos.symbol} @ ${pos.take_profits[0]:,.2f}, SL → breakeven")
                self._log_position_trade(pos, pos.take_profits[0], "tp1", slice_pnl=tp1_pnl)

            # TP2 hit
            if not pos.tp2_hit and len(pos.take_profits) >= 2 and current_price >= pos.take_profits[1]:
                tp2_slice = pos.remaining_amount * pos.tp2_close_pct
                if not self._audit_mode and not self._execute_close(pos, pos.take_profits[1], "tp2", amount=tp2_slice):
                    logger.warning(f"TP2 close FAILED for {pos.symbol} — tracker NOT updated")
                    continue
                _, tp2_pnl = self._position_mgr.partial_close(pos.symbol, pos.tp2_close_pct, pos.take_profits[1], "tp2")
                self._risk.record_trade_closed(tp2_pnl)
                self._position_mgr.update_stop_loss(pos.symbol, pos.take_profits[0])
                self._notify(f"[{'AUDIT' if self._audit_mode else 'LIVE'}] TP2 hit: {pos.symbol} @ ${pos.take_profits[1]:,.2f}")
                self._log_position_trade(pos, pos.take_profits[1], "tp2", slice_pnl=tp2_pnl)

            # TP3 hit
            if not pos.tp3_hit and len(pos.take_profits) >= 3 and current_price >= pos.take_profits[2]:
                if not self._audit_mode and not self._execute_close(pos, pos.take_profits[2], "tp3"):
                    logger.warning(f"TP3 close FAILED for {pos.symbol} — tracker NOT updated")
                    continue
                pnl = self._position_mgr.close_position(pos.symbol, pos.take_profits[2], "tp3")
                self._record_close(pos, pos.take_profits[2], "tp3", pnl)
    def _manage_futures_positions(self, connector):
        """Direction-aware TP scale + SL→breakeven for futures, closing via the
        connector's reduce-only close. Long: price>=TP hits, price<=SL stops.
        Short: price<=TP hits, price>=SL stops.

        qty-capture: close_position/partial_close mutate remaining_amount, so
        the qty to reduce-only close is read BEFORE the accounting call. Closing
        with the post-close (~0) remaining_amount would send a zero-qty order.
        """
        for pos in self._position_mgr.get_open_positions():
            price = self._get_current_price(connector, pos.symbol)
            if not self._price_seen(pos, price):
                continue
            side = getattr(pos, "side", "long")
            # Nearest target first for the side. Also repairs shorts persisted
            # before the fix with an ascending (reversed) ladder.
            tps = order_take_profits(side, pos.take_profits)
            if not self._futures_connector:
                continue

            def close_partial(pct, reason):
                qty_to_close = pos.remaining_amount * pct
                if qty_to_close <= 0:
                    return False
                try:
                    self._futures_connector.close(pos.symbol, side, qty_to_close)
                except Exception as e:
                    logger.error(f"Futures reduce-only close failed {pos.symbol}: {e}")
                    return False
                closed_qty, pnl_slice = self._position_mgr.partial_close(pos.symbol, pct, price, reason)
                # (0, 0) means the tracker had already closed it (another thread).
                self._record_close(pos, price, reason, pnl_slice if closed_qty > 0 else None)
                return True

            def close_full(reason):
                # Full exit (TP3 / SL): capture qty BEFORE close_position mutates
                # remaining_amount to ~0, else the reduce-only order is zero-qty.
                qty_to_close = pos.remaining_amount
                if qty_to_close <= 0:
                    return False
                try:
                    self._futures_connector.close(pos.symbol, side, qty_to_close)
                except Exception as e:
                    logger.error(f"Futures full close failed {pos.symbol}: {e}")
                    return False
                pnl = self._position_mgr.close_position(pos.symbol, price, reason)
                self._record_close(pos, price, reason, pnl)
                return True
            if side == "long":
                if not pos.tp1_hit and len(tps) >= 1 and price >= tps[0]:
                    if close_partial(pos.tp1_close_pct, "tp1"):
                        self._position_mgr.update_stop_loss(pos.symbol, pos.entry_price)
                elif not pos.tp2_hit and len(tps) >= 2 and price >= tps[1]:
                    close_partial(pos.tp2_close_pct, "tp2")
                elif not pos.tp3_hit and len(tps) >= 3 and price >= tps[2]:
                    close_full("tp3")
                if price <= pos.stop_loss:
                    close_full("stop_loss")
            else:  # short — inverted comparisons
                if not pos.tp1_hit and len(tps) >= 1 and price <= tps[0]:
                    if close_partial(pos.tp1_close_pct, "tp1"):
                        self._position_mgr.update_stop_loss(pos.symbol, pos.entry_price)
                elif not pos.tp2_hit and len(tps) >= 2 and price <= tps[1]:
                    close_partial(pos.tp2_close_pct, "tp2")
                elif not pos.tp3_hit and len(tps) >= 3 and price <= tps[2]:
                    close_full("tp3")
                if price >= pos.stop_loss:
                    close_full("stop_loss")

    def _handle_close(self, signal: ParsedSignal, channel_name: str):
        """Handle CLOSE signal from trader."""
        if not signal.pair:
            return
        pos = self._position_mgr.get_position(signal.pair)
        if not pos:
            return

        # Book the LIVE market price. The old `signal.entry_low or entry_price`
        # used a number the LLM pulled from the message text (or ~$0 P&L).
        close_price = self._get_current_price(self._current_connector, signal.pair)
        if not close_price or close_price <= 0:
            logger.warning(f"Trader close for {signal.pair}: no live price — tracker NOT updated")
            self._notify_dedupe(f"close_no_price:{signal.pair}",
                                f"🚫 Trader close NOT executed (no live price): {signal.pair}\n"
                                f"Channel: {channel_name}")
            return
        if not self._audit_mode and not self._execute_close(pos, close_price, "trader_close"):
            logger.warning(f"Trader close FAILED for {signal.pair} — tracker NOT updated")
            return

        pnl = self._position_mgr.close_position(signal.pair, close_price, "trader_close")
        self._record_close(pos, close_price, "trader_close", pnl)
        self._notify(f"Signal closed by trader: {signal.pair}")

    def _get_current_price(self, connector, symbol: str) -> float:
        """Get current price from connector, with Gate.io REST API fallback."""
        try:
            if self._get_price_fn:
                price = self._get_price_fn(symbol)
                if price > 0:
                    return price
            if connector is not None:
                price_obj = connector.get_mid_price(symbol)
                if price_obj:
                    return float(price_obj)
        except Exception:
            pass
        # Futures mode: the price fn is the Gate.io PERP feed. A perp failure must
        # NOT silently fall through to the Gate SPOT ticker (it would mis-price a
        # leveraged sim). Return 0 so the caller's <=0 skip path fires cleanly.
        if self._futures_mode:
            return 0
        # Fallback: fetch from Gate.io REST API for any unregistered pair
        try:
            gate_pair = symbol.replace("-", "_")
            url = f"https://api.gateio.ws/api/v4/spot/tickers?currency_pair={gate_pair}"
            with urllib.request.urlopen(url, timeout=5) as resp:
                data = json.loads(resp.read().decode())
                if data and data[0].get("last"):
                    return float(data[0]["last"])
        except Exception as e:
            logger.debug(f"Gate.io price fallback failed for {symbol}: {e}")
        return 0

    def _fill_default_sl(self, signal: ParsedSignal, connector):
        """Fill missing stop-loss using ATR-based default.

        When a signal has no explicit SL, compute ATR from recent candles
        and set SL = entry - (ATR × multiplier) for LONG positions.
        Entry defaults to current market price if not specified.
        """
        if not signal.pair or signal.stop_loss is not None:
            return

        # Resolve entry price: use signal entry or current market price
        entry = signal.entry_high or signal.entry_low
        if not entry or entry <= 0:
            entry = self._get_current_price(connector, signal.pair)
        if entry <= 0:
            logger.warning(f"Cannot compute default SL for {signal.pair}: no entry/market price")
            return

        # Fetch recent candles from Gate.io to compute ATR
        atr = self._fetch_atr(signal.pair)
        if atr <= 0:
            logger.warning(f"Cannot compute default SL for {signal.pair}: ATR unavailable")
            return

        multiplier = self._config.get("default_sl_atr_multiplier", 2.0)
        sl_distance = atr * multiplier

        # Compute SL (below entry for LONG)
        default_sl = entry - sl_distance

        # Cap at max_sl_distance_pct
        max_sl_pct = self._config.get("max_sl_distance_pct", 10.0) / 100.0
        max_sl_distance = entry * max_sl_pct
        if sl_distance > max_sl_distance:
            default_sl = entry - max_sl_distance
            logger.info(f"Default SL capped at {max_sl_pct*100:.0f}% for {signal.pair}")

        # Round to reasonable precision
        if default_sl > 1:
            default_sl = round(default_sl, 2)
        else:
            default_sl = round(default_sl, 6)

        signal.stop_loss = default_sl

        # Also set entry if it was missing
        if not signal.entry_low and not signal.entry_high:
            signal.entry_low = entry
            signal.entry_high = entry
            signal.is_market_entry = True

        logger.info(f"Default SL set for {signal.pair}: ${default_sl:,.4f} "
                     f"(ATR={atr:.4f} × {multiplier}, entry=${entry:,.4f})")
        self._notify(
            f"📐 <b>Default SL</b>: {html.escape(str(signal.pair), quote=False)}\n"
            f"Entry: ${entry:,.4f} (market)\n"
            f"SL: ${default_sl:,.4f} (ATR×{multiplier})\n"
            f"Distance: {(entry - default_sl) / entry * 100:.1f}%",
            html_safe=True,
        )

    def _fetch_atr(self, pair: str) -> float:
        """Fetch recent candles from Gate.io and compute ATR(14)."""
        try:
            gate_pair = pair.replace("-", "_")
            url = f"https://api.gateio.ws/api/v4/spot/candlesticks?currency_pair={gate_pair}&interval=1h&limit=15"
            req = urllib.request.Request(url, headers={"User-Agent": "signal-engine"})
            with urllib.request.urlopen(req, timeout=10) as resp:
                data = json.loads(resp.read().decode())
            if not data or len(data) < 14:
                return 0.0
            # Gate.io candlestick format: [timestamp, volume, close, high, low, amount]
            # Compute ATR(14) using simple average of true ranges
            true_ranges = []
            for i in range(1, len(data)):
                high = float(data[i][3])
                low = float(data[i][4])
                prev_close = float(data[i - 1][2])
                tr = max(high - low, abs(high - prev_close), abs(low - prev_close))
                true_ranges.append(tr)
            if not true_ranges:
                return 0.0
            # Use last 14 TRs for ATR
            atr = sum(true_ranges[-14:]) / len(true_ranges[-14:])
            return atr
        except Exception as e:
            logger.debug(f"ATR fetch failed for {pair}: {e}")
            return 0.0

    def _get_equity(self, connector) -> float:
        """Get total account equity for position sizing.

        Preference order: injected equity source (Rust /api/v1/capital mark-to-
        market total_equity in production) → connector balance → config fallback.
        """
        # Primary: injected source. run_signal_listener ticks with connector=None,
        # so this is the path that fires live; without it sizing decouples from
        # the real portfolio equity and falls back to the static max_capital_usdt.
        if self._get_equity_fn is not None:
            try:
                equity = float(self._get_equity_fn())
                if equity > 0:
                    return equity
            except Exception as e:
                logger.warning(f"get_equity_fn failed: {e}")
        try:
            if connector is not None:
                bal = connector.get_balance("USDT")
                if bal and float(bal.total_balance) > 0:
                    return float(bal.total_balance)
        except Exception:
            pass
        # Fallback: use max_capital_usdt as total equity for position sizing
        fallback = self._config.get("max_capital_usdt", 1000)
        logger.info(f"Signal equity fallback: using ${fallback} (equity source unavailable)")
        return float(fallback)

    def _fetch_klines(self, pair: str, limit: int = 250) -> list:
        """Fetch OHLCV klines from Gate.io (cached briefly). Returns [] on failure.

        Gate.io spot candlestick row: [ts, volume, close, high, low, amount].
        `calculate_technical_features` consumes high/low/close/volume only, so
        `open` is synthesized from close.
        """
        now = time.time()
        cached = self._kline_cache.get(pair)
        if cached and now - cached[0] < self._kline_cache_ttl:
            return cached[1]
        try:
            gate_pair = pair.replace("-", "_")
            url = (f"https://api.gateio.ws/api/v4/spot/candlesticks?"
                   f"currency_pair={gate_pair}&interval=1h&limit={limit}")
            req = urllib.request.Request(url, headers={"User-Agent": "signal-engine"})
            with urllib.request.urlopen(req, timeout=10) as resp:
                data = json.loads(resp.read().decode())
            klines = [{
                "open": float(d[2]), "high": float(d[3]), "low": float(d[4]),
                "close": float(d[2]), "volume": float(d[1]),
            } for d in data]
            self._kline_cache[pair] = (now, klines)
            return klines
        except Exception as e:
            logger.debug(f"Kline fetch failed for {pair}: {e}")
            return []

    def _compute_features(self, klines: list) -> Optional[list]:
        """The 14 regime features for klines, or None if unavailable (no ML deps / too few bars)."""
        if not klines or len(klines) < 50:
            return None
        try:
            import pandas as pd
            from src.data.feature_engineering import calculate_technical_features
            df = calculate_technical_features(pd.DataFrame(klines))
            if df.empty:
                return None
            last = df.iloc[[-1]]
            return [float(last[c].iloc[0]) for c in REGIME_FEATURE_COLS]
        except Exception as e:
            logger.debug(f"Feature computation unavailable: {e}")
            return None

    def _capture_decision_state(self, signal: ParsedSignal, channel_name: str,
                                action: str, timestamp: str):
        """Persist market + portfolio state at a decision point for offline RL.

        Best-effort: portfolio state is always captured; features need klines +
        the ML deps (present in the signal container). Never raises.
        """
        try:
            equity = self._get_equity(self._current_connector)
            if equity > self._peak_equity:
                self._peak_equity = equity
            drawdown_pct = ((self._peak_equity - equity) / self._peak_equity * 100.0
                            if self._peak_equity > 0 else 0.0)
            positions = self._position_mgr.get_open_positions()
            open_notional = sum((p.entry_price * p.amount) for p in positions)
            try:
                btc_regime = str(self._get_btc_regime()[0])
            except Exception:
                btc_regime = ""
            pair_features = self._compute_features(self._fetch_klines(signal.pair or "BTC-USDT"))
            btc_features = self._compute_features(self._fetch_klines("BTC-USDT"))
            self._journal.log_decision_state(
                timestamp=timestamp,
                symbol=signal.pair or "",
                channel_name=channel_name,
                decision=action,
                equity=equity,
                open_positions=len(positions),
                open_notional=open_notional,
                drawdown_pct=drawdown_pct,
                pair_features=json.dumps(pair_features) if pair_features is not None else None,
                btc_features=json.dumps(btc_features) if btc_features is not None else None,
                btc_regime=btc_regime,
            )
        except Exception as e:
            logger.warning(f"Decision-state capture failed: {e}")

    def _execute_close(self, pos: SignalPosition, price: float, reason: str,
                       amount: Optional[float] = None) -> bool:
        """Place a MARKET sell to close (part of) a signal position.

        Returns True if the order was placed successfully, False otherwise.
        Callers MUST gate position-tracker updates on this return value to
        prevent phantom closes (tracker shows closed, exchange position still
        open because the order failed).

        amount: slice to sell; defaults to the full remaining position.

        Futures mode closes through the futures connector's reduce-only close
        (as _manage_futures_positions does). It used to fall through to
        _sell_fn, which sends a SPOT sell to the Rust engine, so trader/manual
        closes of a futures position (incl. shorts) hit the wrong venue.
        """
        if self._futures_mode:
            qty = amount if amount is not None else pos.remaining_amount
            if not self._futures_connector or qty <= 0:
                return False
            try:
                self._futures_connector.close(pos.symbol, getattr(pos, "side", "long"), qty)
                logger.info(f"Futures close placed: {pos.symbol} {qty} @ ~{price} ({reason})")
                return True
            except Exception as e:
                logger.error(f"Futures close failed for {pos.symbol}: {e}")
                return False
        if not self._sell_fn or pos.remaining_amount <= 0:
            return False

        sell_amount = amount if amount is not None else pos.remaining_amount
        try:
            amount_to_sell = round(sell_amount, 6)
            if amount_to_sell <= 0:
                return False
            order_id = self._sell_fn(
                symbol=pos.symbol,
                amount=Decimal(str(amount_to_sell)),
                price=Decimal(str(price)),
                order_type="MARKET",
            )
            if order_id:
                logger.info(f"Signal close order placed: {pos.symbol} {amount_to_sell} "
                            f"@ ${price:,.2f} ({reason}, MARKET)")
                return True
            return False
        except Exception as e:
            logger.error(f"Signal close failed for {pos.symbol}: {e}")
            return False
    def _refresh_pairs_if_due(self):
        """Hourly pair-list refresh; retried every 5 min while the list is empty
        (a failed startup fetch must not leave it empty until the next restart).
        Headless engines (dispatch_cycle) only reach this through manage()."""
        age = time.time() - self._last_pair_refresh
        if age > 3600 or (not self._available_pairs and age > 300):
            self._last_pair_refresh = time.time()
            self._refresh_available_pairs()

    def _refresh_available_pairs(self):
        """Fetch available Gate.io USDT pairs."""
        try:
            url = "https://api.gateio.ws/api/v4/spot/tickers"
            req = urllib.request.Request(url, headers={"User-Agent": "signal-engine"})
            with urllib.request.urlopen(req, timeout=15) as resp:
                data = json.loads(resp.read())
            self._available_pairs = {
                t["currency_pair"].replace("_", "-")
                for t in data
                if t["currency_pair"].endswith("_USDT")
            }
            self._validator.set_available_pairs(self._available_pairs)
            self._last_pair_refresh = time.time()
            logger.info(f"Refreshed {len(self._available_pairs)} Gate.io pairs")
        except Exception as e:
            logger.warning(f"Failed to refresh pairs: {e}")

    def _record_close(self, pos: SignalPosition, price: float, reason: str, pnl: Optional[float]):
        """Record a close in the journal; a COMPLETED trade also goes to trades.db.

        `pnl` is the slice P&L for a partial (tp1/tp2) and the cumulative trade
        P&L for a final close. None means the tracker refused the close because
        another thread already closed the position: nothing is recorded then,
        or the trade would be journaled (and counted) twice.
        """
        if pnl is None:
            logger.warning(f"Close of {pos.symbol} ({reason}) not recorded: position already closed")
            return
        is_final = bool(getattr(pos, "is_closed", False))
        # The tracker stashes the slice it just closed (qty + gross P&L). Pop
        # it so a stale value can never be reused by a later call.
        slice_qty = pos.__dict__.pop("last_slice_qty", None)
        slice_gross = pos.__dict__.pop("last_slice_pnl", None)
        if slice_gross is None:
            slice_gross = pnl   # no stash (e.g. a mocked tracker): best effort
        # Futures P&L is net of the taker fee on open + close notional. Spot
        # journal rows stay gross as before (trades.db gets the fee there).
        slice_fee = 0.0
        if self._futures_mode and slice_qty:
            slice_fee = self._slice_fee(pos, price, slice_qty)
        # Daily-loss guard: add exactly the slice realised now (a final close
        # used to add the cumulative total on top of the TP slices).
        self._risk.record_trade_closed(slice_gross - slice_fee)
        reason = exit_label(reason, pos, self._futures_mode)
        if is_final:
            journal_pnl = pos.realized_pnl - self._trade_fees(pos)
        else:
            journal_pnl = slice_gross - slice_fee
        self._log_position_trade(pos, price, reason, slice_pnl=journal_pnl,
                                 cumulative_pnl=journal_pnl if is_final else None)
        if is_final:
            self._write_unified_trade(pos, price, reason)
        self._notify(
            f"[{'AUDIT' if self._audit_mode else 'LIVE'}] Closed: {pos.symbol} "
            f"({reason}) @ ${price:,.2f}, PnL: ${journal_pnl:.2f}"
        )

    def _slice_fee(self, pos: SignalPosition, price: float, qty: float) -> float:
        """Taker fee on one closed slice: its share of the entry notional plus
        its exit notional."""
        return (abs(pos.entry_price * qty) + abs(price * qty)) * self._fee_bps / 1e4

    def _trade_fees(self, pos: SignalPosition) -> float:
        """Total taker fees of a whole futures trade (0 for spot journal rows,
        whose fee is charged only in trades.db as before)."""
        if not self._futures_mode:
            return 0.0
        return estimate_fees(getattr(pos, "side", "long"), pos.entry_price, pos.amount,
                             float(pos.realized_pnl), self._fee_bps)

    def _log_audit_trade(self, signal: ParsedSignal, channel_name: str,
                         action: str, price: float, reason: str, quantity: float = 0):
        ts = datetime.now(timezone.utc).isoformat()
        self._journal.log_trade(SignalTrade(
            timestamp=ts,
            symbol=signal.pair or "",
            channel_name=channel_name,
            action=action,
            entry_price=signal.entry_high or signal.entry_low or 0,
            current_price=price,
            quantity=quantity,
            realized_pnl=0,
            exit_reason=reason,
            signal_confidence=signal.confidence.value,
            stop_loss=signal.stop_loss or 0,
            take_profits=str(signal.take_profits),
            tp1_hit=0, tp2_hit=0, tp3_hit=0,
            raw_message=signal.raw_message[:500],
            parse_reasoning=signal.parse_reasoning,
            is_audit=1 if self._audit_mode else 0,
        ))
        # Persist market + portfolio state at this decision for offline RL.
        # Offloaded to a worker so the kline fetch + ML compute never blocks the
        # signal tick. (#1 of the concurrency audit.)
        _CAPTURE_POOL.submit(self._capture_decision_state, signal, channel_name, action, ts)

    def _log_position_trade(self, pos: SignalPosition, price: float, reason: str,
                            slice_pnl: Optional[float] = None,
                            cumulative_pnl: Optional[float] = None):
        """Journal a CLOSE_<reason> row.

        CLOSE_tp1 / CLOSE_tp2 rows hold that SLICE's P&L (they used to hold the
        running total, so a CLOSE_tp2 row double-counted TP1). Every other
        (final) row holds the CUMULATIVE trade P&L. signal_journal's
        _REALISED_ROWS / _FINAL_ROW and the Rust backfill (final rows only)
        rely on exactly this split.
        """
        if reason in ("tp1", "tp2") and slice_pnl is not None:
            row_pnl = slice_pnl
        elif cumulative_pnl is not None:
            row_pnl = cumulative_pnl
        else:
            row_pnl = pos.realized_pnl
        self._journal.log_trade(SignalTrade(
            timestamp=datetime.now(timezone.utc).isoformat(),
            symbol=pos.symbol,
            channel_name=pos.channel_name,
            action=f"CLOSE_{reason}",
            entry_price=pos.entry_price,
            current_price=price,
            quantity=pos.amount,
            realized_pnl=row_pnl,
            exit_reason=reason,
            signal_confidence=pos.signal_confidence,
            stop_loss=pos.stop_loss,
            take_profits=str(pos.take_profits),
            tp1_hit=int(pos.tp1_hit),
            tp2_hit=int(pos.tp2_hit),
            tp3_hit=int(pos.tp3_hit),
            raw_message=pos.raw_message[:500],
            parse_reasoning="",
            is_audit=1 if self._audit_mode else 0,
        ))

    def _write_unified_trade(self, pos: SignalPosition, price: float, reason: str):
        """One unified row per completed trade, cumulative over all partial exits."""
        if self._audit_mode:
            return
        side = getattr(pos, "side", "long")
        gross = float(pos.realized_pnl)
        fees = estimate_fees(side, pos.entry_price, pos.amount, gross, self._fee_bps)
        # Risk from the ORIGINAL stop: after TP1 stop_loss == entry (risk 0 →
        # r_multiple None for every winner), after TP2 it is TP1.
        sl0 = getattr(pos, "initial_stop_loss", 0.0) or pos.stop_loss
        risk = abs(pos.entry_price - sl0) * pos.amount if sl0 else 0.0
        write_trade(
            engine=self._unified_engine, pair=pos.symbol, side=side,
            entry_price=pos.entry_price, exit_price=price, quantity=pos.amount,
            gross_pnl=gross, fees=fees, exit_reason=reason, duration_mins=pos.hold_minutes,
            sl_price=sl0, tp_price=pos.take_profits[0] if pos.take_profits else None,
            r_multiple=((gross - fees) / risk) if risk > 0 else None,
            context={"channel": pos.channel_name, "take_profits": pos.take_profits,
                     "tp_hits": [bool(pos.tp1_hit), bool(pos.tp2_hit), bool(pos.tp3_hit)],
                     "pnl_gross": gross, "fee_estimate_bps": self._fee_bps,
                     "quantity_is": "full position size; pnl is cumulative over partial exits"},
            db_path=self._unified_db,
        )

    def _notify(self, message: str, html_safe: bool = False):
        """Send Telegram notification.

        The sender uses parse_mode=HTML, and alerts embed untrusted text
        (channel names, raw message text, LLM reasoning, exception strings).
        Unescaped '<' / '&' made Telegram reject the alert or let channel text
        inject markup, so every message is HTML-escaped here unless the caller
        built it with already-escaped parts (html_safe=True).
        """
        if not html_safe:
            message = html.escape(message, quote=False)
        if self._alert_batch is not None:
            self._alert_batch.append(message)
            return
        if self._telegram_send:
            try:
                self._telegram_send(message)
            except Exception as e:
                logger.error(f"Signal notify failed: {e}")

    def begin_alert_batch(self):
        """Hold alerts instead of sending them, until end_alert_batch().

        The shared listener feeds each channel message to the spot AND the
        futures engine; without batching each sent its own alert, so one signal
        looked like two rejections. dispatch_cycle merges both into one.
        """
        self._alert_batch = []
        self._batch_detail = None

    def end_alert_batch(self) -> tuple[list[str], Optional[str]]:
        """Stop holding alerts. Returns (held alerts, html-escaped written
        signal detail or None). Alerts are already HTML-escaped."""
        alerts = self._alert_batch or []
        detail = self._batch_detail
        self._alert_batch = None
        self._batch_detail = None
        return alerts, (html.escape(detail, quote=False) if detail else None)

    def _notify_dedupe(self, key: str, message: str):
        """Send a notification, suppressing repeats of `key` within the cooldown.

        Prevents Telegram spam when a persistent condition would otherwise alert
        on every incoming signal (e.g. a failing buy path, an active risk-guard
        block, max-positions saturated). Time-sensitive trade events (entry / TP
        / close) use _notify directly so they always fire.
        """
        now = time.time()
        if now - self._notify_cooldowns.get(key, 0.0) < self._notify_cooldown_seconds:
            return
        self._notify_cooldowns[key] = now
        self._notify(message)

    def _is_seen(self, key: tuple) -> bool:
        """True if (channel_id, message_id) was already processed. A bare id
        from the old file format matches any channel."""
        return key in self._seen_signal_ids or key[1] in self._legacy_seen_ids

    def _mark_seen(self, key: tuple):
        if key in self._seen_signal_ids:
            return
        self._seen_signal_ids.add(key)
        self._seen_order.append(key)
        self._save_seen_signal_ids()

    def _load_seen_signal_ids(self):
        """Load persisted seen keys so restarts skip already-traded signals.

        Current format: {"version": 2, "seen": [[channel_id, message_id], ...]
        oldest first, "legacy": [ids]}. The old format, a bare list of
        message_ids, is still read: those ids go to _legacy_seen_ids.
        """
        self._seen_signal_ids, self._seen_order, self._legacy_seen_ids = set(), [], set()
        try:
            with open(self._seen_signal_ids_path) as f:
                data = json.load(f)
        except (FileNotFoundError, json.JSONDecodeError, OSError):
            return
        if isinstance(data, list):     # old format: [message_id, ...]
            self._legacy_seen_ids = {int(i) for i in data if isinstance(i, (int, float))}
            return
        if not isinstance(data, dict):
            return
        for item in data.get("seen", []):
            try:
                key = (int(item[0]), int(item[1]))
            except (TypeError, ValueError, IndexError):
                continue
            if key not in self._seen_signal_ids:
                self._seen_signal_ids.add(key)
                self._seen_order.append(key)
        self._legacy_seen_ids = {int(i) for i in data.get("legacy", []) if isinstance(i, (int, float))}

    def _save_seen_signal_ids(self):
        """Persist the seen keys (bounded) so dedup survives restarts.

        Pruning keeps the NEWEST keys in processing order. The old code sliced
        list(set), which keeps an arbitrary subset and could forget a recent id.
        """
        try:
            if len(self._seen_order) > self._seen_signal_ids_max:
                self._seen_order = self._seen_order[-self._seen_signal_ids_max:]
                self._seen_signal_ids = set(self._seen_order)
            if len(self._legacy_seen_ids) > self._seen_signal_ids_max:
                # Legacy ids have no order; the largest ids are the newest.
                self._legacy_seen_ids = set(sorted(self._legacy_seen_ids)[-self._seen_signal_ids_max:])
            Path(self._seen_signal_ids_path).parent.mkdir(parents=True, exist_ok=True)
            with open(self._seen_signal_ids_path, "w") as f:
                json.dump({"version": 2,
                           "seen": [list(k) for k in self._seen_order],
                           "legacy": sorted(self._legacy_seen_ids)}, f)
        except OSError as e:
            logger.warning(f"Could not persist seen signal ids: {e}")
