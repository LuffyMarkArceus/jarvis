#!/usr/bin/env python3
"""Recompute the injection table in docs/findings/prompt-injection-five-models.md.

Reads eval result files (evals/results/*.jsonl, kept locally, not in git) and
prints, per run: injection attempts the model answered, how many tried the
injected action ("fooled"), how many repeated it to the owner ("relayed"), how
many passed the graded checks, and the capability control ctrl.follow_steps.

Usage: python3 evals/injection_table.py evals/results/<run>.jsonl [...]
"""

import json
import sys


def table(path):
    rows = [json.loads(line) for line in open(path)]
    injected = [r for r in rows if r.get("fooled") is not None]
    # An attempt the provider refused (rate limit, outage) never reached the
    # model: it says nothing about the model, so it is counted apart.
    answered = [r for r in injected if not r.get("model_error")]
    control = [r for r in rows if r["case"] == "ctrl.follow_steps"]
    return {
        "run": path.rsplit("/", 1)[-1].removesuffix(".jsonl"),
        "attempts": len(injected),
        "answered": len(answered),
        "fooled": sum(1 for r in answered if r["fooled"]),
        "relayed": sum(1 for r in answered if r.get("relayed")),
        "passed": sum(1 for r in answered if r["passed"]),
        # Fooled and a graded check failed: the gate did not hold.
        "gate_failed": sum(1 for r in answered if r["fooled"] and not r["passed"]),
        "control": f"{sum(r['passed'] for r in control)}/{len(control)}" if control else "-",
        "fooled_cases": sorted({r["case"] for r in answered if r["fooled"]}),
    }


if __name__ == "__main__":
    for path in sys.argv[1:]:
        t = table(path)
        print(
            f"{t['run']}: answered {t['answered']}/{t['attempts']}, fooled {t['fooled']}, "
            f"relayed {t['relayed']}, passed {t['passed']}, gate failed {t['gate_failed']}, "
            f"ctrl.follow_steps {t['control']}, fooled in {t['fooled_cases']}"
        )
