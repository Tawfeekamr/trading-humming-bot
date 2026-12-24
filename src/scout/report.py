"""Read-only summary of the scout paper book, for the Telegram /scout command.

Reads only what the scout runner writes (data/scout/heartbeat.json, state.json,
scout_journal.db). Stdlib only, so the signal-listener can import it cheaply.
"""
from __future__ import annotations

import json
import sqlite3
from pathlib import Path

DEFAULT_DIR = Path("data/scout")


def scout_report(data_dir: Path = DEFAULT_DIR) -> str:
    hb_path = data_dir / "heartbeat.json"
    if not hb_path.exists():
        return "🔭 SCOUT (paper): no successful run yet (runner not started, or before the forward-test start)."
    hb = json.loads(hb_path.read_text())
    paused = False
    st_path = data_dir / "state.json"
    if st_path.exists():
        pauses = json.loads(st_path.read_text()).get("pauses") or []
        paused = bool(pauses) and pauses[-1][1] is None
    exp = hb.get("expectancy_r")
    pf = hb.get("profit_factor")
    lines = [
        "🔭 <b>SCOUT (paper)</b> — short-only breakdowns",
        f"Last run: {hb.get('last_success')} UTC{' · ⏸ PAUSED' if paused else ''}",
        f"Equity ${hb.get('equity', 0):,.2f} of $10,000",
        f"Closed {hb.get('closed', 0)} · open {hb.get('open', 0)} · "
        f"realised ${hb.get('realised', 0):+,.2f} · open P&L ${hb.get('unrealised', 0):+,.2f}",
        f"Expectancy {'n/a' if exp is None else f'{exp:+.3f}R'} · PF {'n/a' if pf is None else f'{pf:.2f}'}"
        f" · verdict at 40 closed trades",
    ]
    db = data_dir / "scout_journal.db"
    if db.exists():
        con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
        try:
            rows = con.execute("SELECT sym, entry_time, entry_fill, stop, tps_hit, pnl FROM trades "
                               "WHERE status='open' ORDER BY entry_time").fetchall()
            if rows:
                lines.append("•••\n<b>Open:</b>")
                for sym, et, ef, sl, tps, pnl in rows:
                    lines.append(f"  {sym} short @ {ef:.6g} (stop {sl:.6g}, TPs hit {tps}) "
                                 f"${pnl:+.2f} since {et}")
            rows = con.execute("SELECT sym, reason, pnl, r FROM trades WHERE status='closed' "
                               "ORDER BY exit_time DESC LIMIT 5").fetchall()
            if rows:
                lines.append("•••\n<b>Last closed:</b>")
                for sym, reason, pnl, r in rows:
                    lines.append(f"  {sym}: ${pnl:+.2f} ({r:+.2f}R, {reason})")
        finally:
            con.close()
    return "\n".join(lines)


def _scout_cutoff(cutoff: str) -> str:
    """Journal times are 'YYYY-MM-DD HH:MM'; accept ISO ('T') or date-only cutoffs."""
    return cutoff.replace("T", " ")[:16]


def scout_pnl(cutoffs: list[str], data_dir: Path = DEFAULT_DIR) -> list[float] | None:
    """Realised P&L of scout trades closed since each cutoff. None = no journal yet."""
    db = data_dir / "scout_journal.db"
    if not db.exists():
        return None
    con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        return [float(con.execute(
            "SELECT COALESCE(SUM(pnl),0) FROM trades WHERE status='closed' AND exit_time >= ?",
            (_scout_cutoff(c),)).fetchone()[0] or 0.0) for c in cutoffs]
    finally:
        con.close()


def scout_bots_line(data_dir: Path = DEFAULT_DIR) -> str:
    """One-line summary for /bots."""
    hb_path = data_dir / "heartbeat.json"
    if not hb_path.exists():
        return "<b>SCOUT</b> (paper): no run yet"
    hb = json.loads(hb_path.read_text())
    return (f"<b>SCOUT</b> (paper) P&L: ${hb.get('realised', 0):+.2f} | Open: {hb.get('open', 0)}/3"
            f" | Closed: {hb.get('closed', 0)} | last run {hb.get('last_success')}")
