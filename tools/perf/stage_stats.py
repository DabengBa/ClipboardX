"""Paired statistics for the staged probe. Failed and blocked attempts never enter success metrics."""

import math
from statistics import median


def distribution(values):
    values = sorted(values)
    count = len(values)
    if not count:
        return None
    center = median(values)
    return {
        "n": count,
        "min": values[0],
        "median": center,
        "p95": values[math.ceil(count * .95) - 1],
        "p99": values[math.ceil(count * .99) - 1],
        "max": values[-1],
        "mad": median(abs(value - center) for value in values),
        "values": values,
    }


def flatten(record):
    result = {}
    for label, counters in record["samples"].items():
        for name, value in counters.items():
            if type(value) is int:
                result[f"{label}.{name}"] = value
    start = record["events"][0]["elapsed_us"]
    for event in record["events"]:
        name = f"elapsed_us.{event['event']}"
        result.setdefault(name, event["elapsed_us"] - start)
    return result


def paired_summary(pairs, expected_rounds, diagnostics=False):
    def eligible(item):
        if diagnostics:
            return item.get("runtime_valid") is True and bool(item["samples"])
        return item["status"] == "pass"

    complete = [pair for pair in pairs if all(eligible(item) for item in pair)]
    comparisons = []
    for control, treatment in complete:
        control, treatment = flatten(control), flatten(treatment)
        comparisons.append((control, treatment))
    metric_names = sorted(set().union(*(a.keys() & b.keys() for a, b in comparisons)))
    result = {}
    for name in metric_names:
        values = [(a[name], b[name]) for a, b in comparisons if name in a and name in b]
        control = distribution([a for a, _ in values])
        treatment = distribution([b for _, b in values])
        delta = distribution([b - a for a, b in values])
        # Include baseline variability and dispersion in the paired difference.
        noise = max(control["mad"], treatment["mad"], delta["mad"])
        sign_consistent = delta["min"] > 0 or delta["max"] < 0
        discernible = (not diagnostics and expected_rounds >= 5 and len(values) == expected_rounds
                       and sign_consistent and abs(delta["median"]) > noise)
        result[name] = {
            "control": control,
            "treatment": treatment,
            "delta": delta,
            "noise_mad": noise,
            "conclusion": ("direction_observed" if discernible else "inconclusive"),
            "complete": len(values) == expected_rounds,
        }
    return {"expected_pairs": expected_rounds, "included_pairs": len(complete),
            "receipt_scope": "runtime_only" if diagnostics else "accepted",
            "metrics": result}
