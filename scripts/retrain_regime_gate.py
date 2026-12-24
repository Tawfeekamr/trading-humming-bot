"""Promote a freshly trained regime model only if it beats the live one on unseen data.

Used by the monthly retraining workflow (.github/workflows/retrain.yml).
The candidate is trained with ``--train-end`` set ``--holdout-days`` before
today, so the most recent days are unseen by it. Both the candidate and the
current live model are scored on exactly those days, with the same now-cast
labels the trainer uses. The candidate replaces the live model (``.pkl`` and
its ``.metadata.json``) only if (see ``decide``) it beats the current model by
at least ``MIN_MARGIN`` accuracy and doesn't collapse to fewer predicted
classes. With no readable current model nothing is promoted automatically.

    python scripts/retrain_regime_gate.py --pair ETHUSDT \
        --candidate candidates/regime_ETH-USDT_clean.pkl \
        --current models/regime_ETH-USDT_clean.pkl --holdout-days 30
"""
from __future__ import annotations

import argparse
import json
import shutil
import sys
from datetime import date, timedelta
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))


def holdout_accuracy(model_path: str, X, y) -> float:
    from src.ml.regime_classifier import RegimeClassifier

    clf = RegimeClassifier(model_path=model_path, model_type="random_forest")
    clf.load_model()
    pred = clf._active_model.predict(X)
    return float((pred == y.to_numpy()).mean())


MIN_MARGIN = 0.01  # candidate must be at least 1 accuracy point better
# The engine gates trades on the model's CONFIDENCE, so a candidate must not be
# worse calibrated either: its multiclass Brier score on the hold-out may be at
# most this much above the live model's (Dec 2026 audit).
BRIER_TOLERANCE = 0.005


def holdout_brier(model_path: str, X, y) -> float:
    """Multiclass Brier score (mean squared error of the class probabilities)."""
    import numpy as np
    from src.ml.regime_classifier import RegimeClassifier

    clf = RegimeClassifier(model_path=model_path, model_type="random_forest")
    clf.load_model()
    model = clf._active_model
    proba = model.predict_proba(X)
    classes = list(model.classes_)
    onehot = np.zeros_like(proba)
    for i, label in enumerate(y.to_numpy()):
        if label in classes:
            onehot[i, classes.index(label)] = 1.0
    return float(((proba - onehot) ** 2).sum(axis=1).mean())


def pusher_accepts(model_path: str) -> tuple[bool, str]:
    """Would the live regime pusher load this file? Same checks as
    regime_pusher.load_models: metadata/checksum, unpickle, feature contract.
    A model the pusher rejects would silently drop its pair to TA gating."""
    from src.ml import regime_pusher
    from src.ml.regime_classifier import RegimeClassifier

    try:
        regime_pusher.read_metadata(model_path)
        clf = RegimeClassifier(model_path=model_path, model_type="random_forest")
        clf.load_model()
    except Exception as e:
        return False, f"pusher would reject it: {e}"
    if not regime_pusher._declared_feature_contract_ok(clf):
        return False, "pusher would reject it: feature contract mismatch"
    return True, ""


def holdout_predictions(model_path: str, X):
    from src.ml.regime_classifier import RegimeClassifier

    clf = RegimeClassifier(model_path=model_path, model_type="random_forest")
    clf.load_model()
    return clf._active_model.predict(X)


def decide(new_acc: float, cur_acc: float | None, new_classes: int, cur_classes: int,
           true_classes: int, margin: float = MIN_MARGIN,
           new_brier: float | None = None, cur_brier: float | None = None,
           tolerance: float = BRIER_TOLERANCE) -> tuple[str, str]:
    """PROMOTE / KEEP with the reason. A tie no longer promotes; a missing
    current model is not scored as 0 (that promoted any candidate); a
    candidate that is more accurate but worse calibrated is kept out."""
    if cur_acc is None:
        return "KEEP", "no readable current model — promote manually after review"
    if true_classes >= 2 and new_classes < min(cur_classes, true_classes):
        return "KEEP", f"candidate predicts only {new_classes} of {true_classes} classes (collapsed)"
    if new_acc < cur_acc + margin:
        return "KEEP", f"candidate {new_acc:.4f} not ≥ current {cur_acc:.4f} + {margin}"
    if new_brier is not None and cur_brier is not None and new_brier > cur_brier + tolerance:
        return "KEEP", (f"candidate worse calibrated: Brier {new_brier:.4f} > "
                        f"current {cur_brier:.4f} + {tolerance}")
    return "PROMOTE", f"candidate {new_acc:.4f} ≥ current {cur_acc:.4f} + {margin}"


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser()
    p.add_argument("--pair", required=True)
    p.add_argument("--candidate", required=True)
    p.add_argument("--current", required=True)
    p.add_argument("--holdout-days", type=int, default=30)
    args = p.parse_args(argv)

    from src.data.feature_contract import MARKET_FEATURE_COLS
    from src.data.feature_engineering import calculate_technical_features
    from src.data.label_generation import generate_regime_labels_nowcast
    from src.rl.data import load_klines

    today = date.today()
    holdout_start = today - timedelta(days=args.holdout_days)
    # 10 extra days so indicators and the 24-bar label window are warmed up.
    bars = load_klines(args.pair, holdout_start - timedelta(days=10), today)
    labeled = generate_regime_labels_nowcast(calculate_technical_features(bars))
    labeled = labeled[labeled["regime_label"] >= 0].dropna(subset=MARKET_FEATURE_COLS)
    hold = labeled[labeled.index.date > holdout_start]
    if len(hold) < 24 * 7:
        print(f"{args.pair}: only {len(hold)} hold-out rows — keeping the current model")
        return 0
    X, y = hold[MARKET_FEATURE_COLS], hold["regime_label"].astype(int)

    yv = y.to_numpy()
    new_pred = holdout_predictions(args.candidate, X)
    new_acc = float((new_pred == yv).mean())
    new_brier = holdout_brier(args.candidate, X, y)
    cur_acc, cur_classes, cur_brier = None, 0, None
    if Path(args.current).exists():
        try:
            cur_pred = holdout_predictions(args.current, X)
            cur_acc, cur_classes = float((cur_pred == yv).mean()), len(set(cur_pred.tolist()))
            cur_brier = holdout_brier(args.current, X, y)
        except Exception as e:  # unreadable current model: don't treat as 0 accuracy
            print(f"{args.pair}: current model unreadable ({e})")
    decision, reason = decide(new_acc, cur_acc, len(set(new_pred.tolist())), cur_classes,
                              len(set(yv.tolist())), new_brier=new_brier, cur_brier=cur_brier)
    if decision == "PROMOTE":
        ok, why = pusher_accepts(args.candidate)
        if not ok:
            decision, reason = "KEEP", why
    print(json.dumps({"pair": args.pair, "holdout_rows": len(hold), "holdout_start": str(holdout_start),
                      "candidate_accuracy": round(new_acc, 4),
                      "current_accuracy": None if cur_acc is None else round(cur_acc, 4),
                      "candidate_brier": round(new_brier, 4),
                      "current_brier": None if cur_brier is None else round(cur_brier, 4),
                      "decision": decision, "reason": reason}))
    if decision == "PROMOTE":
        shutil.copyfile(args.candidate, args.current)
        meta = Path(args.candidate + ".metadata.json")
        if meta.exists():
            shutil.copyfile(meta, args.current + ".metadata.json")
    return 0


if __name__ == "__main__":
    sys.exit(main())
