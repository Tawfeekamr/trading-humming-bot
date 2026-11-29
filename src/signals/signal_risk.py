"""
signal_risk.py — Risk management for signal copy trading.
"""

import json
import logging
import os
import time
from pathlib import Path
from datetime import datetime, timezone
from typing import Optional

from .futures_math import sl_triggers_before_liquidation
from .signal_parser import ParsedSignal, SignalConfidence

logger = logging.getLogger(__name__)


class LiquidationBufferError(RuntimeError):
    """Stop-loss would be hit only after liquidation — refuse the trade."""


class SignalRiskGuard:
    """Risk management for signal copy trading."""

    def __init__(self, config: dict, state_path: Optional[Path] = None):
        self._capital_pct = config.get("capital_pct", 10.0)
        self._max_capital = config.get("max_capital_usdt", 1000)
        self._max_positions = config.get("max_positions", 3)
        self._per_trade_pct = config.get("per_trade_risk_pct", 3.0)
        self._max_position_pct = config.get("max_position_pct", 25.0)
        self._daily_loss_limit_pct = config.get("daily_loss_limit_pct", 5.0)
        self._max_trades_per_day = config.get("max_trades_per_day", 10)
        self._cooldown_seconds = config.get("cooldown_minutes", 5) * 60

        self._trades_today = 0
        self._daily_pnl = 0.0
        self._signal_budget = 0.0
        self._last_trade_time = 0
        self._halted = False
        self._last_reset_date = ""
        # Daily-loss guard state survives restarts (Nov 2026 audit: a restart
        # wiped _daily_pnl/_halted, so a halted engine resumed trading the same
        # day). None = in-memory only (unit tests that build a bare guard).
        self._state_path = Path(state_path) if state_path else None
        self._load_state()

    def can_trade(self) -> bool:
        """True iff no risk rule blocks a new trade."""
        return self.block_reason() is None

    def block_reason(self) -> Optional[str]:
        """Why a new trade is currently blocked, or None if it isn't.

        Single source of truth — can_trade() delegates here, so the reason
        surfaced in the Telegram block alert always matches the decision. Order
        mirrors the historical can_trade checks: halt > max-trades > cooldown.
        """
        self._maybe_reset_daily()
        if self._halted:
            return "halted (daily loss limit hit)"
        if self._trades_today >= self._max_trades_per_day:
            return f"max trades/day reached ({self._trades_today}/{self._max_trades_per_day})"
        remaining = self._cooldown_seconds - (time.time() - self._last_trade_time)
        if remaining > 0:
            return f"cooldown active ({int(remaining)}s left)"
        return None

    def get_budget_for_trade(self, signal: ParsedSignal, total_equity: float, leverage: Optional[float] = None) -> float:
        """Calculate position size based on confidence and risk per trade."""
        if leverage is not None and signal.stop_loss and signal.entry_high:
            side = "short" if signal.action and signal.action.value == "OPEN_SHORT" else "long"
            if not sl_triggers_before_liquidation(side, signal.entry_high, signal.stop_loss, leverage):
                raise LiquidationBufferError(
                    f"SL {signal.stop_loss} beyond est. liquidation for {leverage}x {side}")

        total_budget = min(self._max_capital, total_equity * self._capital_pct / 100)
        self._signal_budget = total_budget

        conf_multiplier = {
            SignalConfidence.HIGH: 1.0,
            SignalConfidence.MEDIUM: 0.66,
            SignalConfidence.LOW: 0.33,
        }
        mult = conf_multiplier.get(signal.confidence, 0.33)
        risk_amount = total_budget * self._per_trade_pct / 100 * mult

        # Per-trade notional cap: the most capital deployed into a single
        # signal. Replaces the old total_budget/max_positions flat slice so a
        # favorable risk:reward can deploy up to max_position_pct of the budget.
        # (risk_amount / sl_distance still bounds the $ loss at per_trade_risk_pct
        # of capital on a stop-out — raising this cap deploys more notional at
        # the same $ risk, it does not increase the loss if stopped.)
        max_notional = total_budget * self._max_position_pct / 100

        # Side-aware stop distance. A short's stop sits ABOVE entry, so the old
        # long-only (entry_high - stop) was negative for every short and shorts
        # always got max notional regardless of the stop. Measure from the
        # entry edge FARTHEST from the stop (long: entry_high, short: entry_low)
        # so the realised loss on a stop-out never exceeds risk_amount.
        is_short = bool(signal.action and signal.action.value == "OPEN_SHORT")
        if is_short:
            entry_edge = signal.entry_low or signal.entry_high
        else:
            entry_edge = signal.entry_high or signal.entry_low
        if signal.stop_loss and entry_edge:
            if is_short:
                sl_distance_pct = (signal.stop_loss - entry_edge) / entry_edge
            else:
                sl_distance_pct = (entry_edge - signal.stop_loss) / entry_edge
            if sl_distance_pct > 0:
                position_size = risk_amount / sl_distance_pct
                return min(position_size, max_notional)

        return max_notional

    def record_trade_opened(self):
        self._maybe_reset_daily()
        self._trades_today += 1
        self._last_trade_time = time.time()
        self._save_state()

    def record_trade_closed(self, pnl: float):
        """Add ONE realised P&L slice to today's total.

        Callers must pass each realised slice exactly once (a TP partial, then
        only the remaining part on the final close), never a cumulative total.
        """
        self._maybe_reset_daily()
        self._daily_pnl += pnl
        if (self._signal_budget > 0 and
                self._daily_pnl <= -(self._signal_budget * self._daily_loss_limit_pct / 100)):
            self._halted = True
            logger.warning(f"Signal engine halted: daily loss {self._daily_pnl:.2f} exceeded limit")
        self._save_state()

    def get_status(self) -> dict:
        self._maybe_reset_daily()
        return {
            "trades_today": self._trades_today,
            "max_trades": self._max_trades_per_day,
            "daily_pnl": self._daily_pnl,
            "budget": self._signal_budget,
            "halted": self._halted,
            "cooldown_remaining": max(0, self._cooldown_seconds - (time.time() - self._last_trade_time)),
        }

    @staticmethod
    def _today() -> str:
        return datetime.now(timezone.utc).strftime("%Y-%m-%d")

    def _maybe_reset_daily(self):
        today = self._today()
        if today != self._last_reset_date:
            self._trades_today = 0
            self._daily_pnl = 0.0
            self._halted = False
            self._last_reset_date = today
            self._save_state()

    def _load_state(self):
        """Restore today's guard state. A file from an earlier UTC day is
        ignored, so the guard starts a new day fresh."""
        if self._state_path is None:
            return
        try:
            data = json.loads(self._state_path.read_text())
        except FileNotFoundError:
            return
        except (OSError, ValueError) as e:
            logger.warning(f"Could not read signal risk state {self._state_path}: {e}")
            return
        if not isinstance(data, dict) or data.get("day") != self._today():
            return
        try:
            self._daily_pnl = float(data.get("daily_pnl", 0.0))
            self._halted = bool(data.get("halted", False))
            self._trades_today = int(data.get("trades_today", 0))
            # The halt threshold is a % of the budget; without it a restored
            # loss could not re-trip the halt until the next sizing call.
            self._signal_budget = float(data.get("budget", 0.0))
            self._last_reset_date = data["day"]
            logger.info(f"Signal risk state restored: day={self._last_reset_date} "
                        f"pnl={self._daily_pnl:.2f} trades={self._trades_today} halted={self._halted}")
        except (TypeError, ValueError) as e:
            logger.warning(f"Ignoring malformed signal risk state: {e}")

    def _save_state(self):
        if self._state_path is None:
            return
        try:
            self._state_path.parent.mkdir(parents=True, exist_ok=True)
            tmp = self._state_path.with_suffix(self._state_path.suffix + ".tmp")
            tmp.write_text(json.dumps({
                "day": self._last_reset_date,
                "daily_pnl": self._daily_pnl,
                "halted": self._halted,
                "trades_today": self._trades_today,
                "budget": self._signal_budget,
            }))
            os.replace(tmp, self._state_path)
        except OSError as e:
            logger.warning(f"Could not persist signal risk state: {e}")
