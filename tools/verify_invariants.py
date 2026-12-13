"""Check integer models for pin ranks, hot index, paste queue, and geometry with z3-solver.

This offline verification script is not required at build time or runtime.
"""

from z3 import And, If, Implies, Ints, Not, Or, Solver, sat, unsat


def prove(name, assumptions, claim):
    solver = Solver()
    solver.add(assumptions)
    if solver.check() != sat:
        raise RuntimeError(f"assumptions for {name!r} are unsatisfiable")
    solver.add(Not(claim))
    result = solver.check()
    if result != unsat:
        raise RuntimeError(
            (name, result, solver.model() if result == sat else solver.reason_unknown())
        )
    print(f"PASS {name}")


def between(x, low, high):
    return And(low <= x, x <= high)


def check_pins():
    # Dense input and a clamped target. Injections into equal-size finite sets are bijections.
    n, old, new, x, y = Ints("n old new x y")
    valid = And(1 <= n, n < 2**63 - 1)

    def moved(i):
        return If(
            i == old,
            new,
            If(
                And(old < i, i <= new),
                i - 1,
                If(And(new <= i, i < old), i + 1, i),
            ),
        )

    def inserted(i):
        return If(i >= new, i + 1, i)

    def deleted(i):
        return If(i > old, i - 1, i)

    pair = And(valid, 1 <= x, x < y, y <= n)
    move = And(valid, between(old, 1, n), between(new, 1, n))
    prove(
        "pin move stays within bounds and lands on target",
        And(move, between(x, 1, n)),
        And(between(moved(x), 1, n), moved(old) == new),
    )
    prove("pin move is collision-free", And(pair, move), moved(x) != moved(y))
    prove(
        "pin insert opens a unique slot",
        And(valid, between(new, 1, n + 1), between(x, 1, n)),
        And(between(inserted(x), 1, n + 1), inserted(x) != new),
    )
    prove(
        "pin insert preserves relative order",
        And(pair, between(new, 1, n + 1)),
        inserted(x) < inserted(y),
    )
    prove(
        "pin delete compacts remaining slots",
        And(valid, between(old, 1, n), between(x, 1, n), x != old),
        between(deleted(x), 1, n - 1),
    )
    prove(
        "pin delete preserves relative order",
        And(pair, between(old, 1, n), x != old, y != old),
        deleted(x) < deleted(y),
    )


def check_index():
    n, hole, x, y = Ints("n hole x y")
    valid = And(n >= 1, between(hole, 0, n - 1))
    retained = And(valid, between(x, 0, n - 1), x != hole)
    remap = lambda i: If(i == n - 1, hole, i)
    prove("swap-remove stays within bounds", retained, between(remap(x), 0, n - 2))
    prove(
        "swap-remove is collision-free",
        And(retained, between(y, 0, n - 1), y != hole, y != x),
        remap(x) != remap(y),
    )
    protected, cap, rank = Ints("protected cap rank")
    keep = If(protected > cap, protected, cap)
    prove(
        "partition retains all protected items",
        And(cap >= 0, between(protected, 0, n), between(rank, 0, protected - 1)),
        And(rank < keep, Implies(keep > cap, keep == protected)),
    )
    # All cold rows are unpinned. Timestamp ties are broken by descending ID.
    t, i, u, j, v, k = Ints("t i u j v k")
    after = lambda a, b, c, d: Or(a < c, And(a == c, b < d))
    prove(
        "covered page tail strictly precedes every cold row",
        And(Not(after(u, j, t, i)), after(u, j, v, k)),
        after(t, i, v, k),
    )


def check_queue():
    n, c, cap, a, b = Ints("n c cap a b")
    valid = And(between(c, 0, n), n <= cap)
    prove(
        "full queue can append after compacting consumed prefix",
        And(valid, n == cap, c > 0),
        between(n - c + 1, 1, cap),
    )
    prove(
        "stable filter preserves pending item count",
        And(valid, between(a, 0, c), between(b, 0, n - c)),
        And(between(c - a, 0, n - a - b), n - a - b - (c - a) == n - c - b),
    )


def check_geometry():
    left, right, size, margin = Ints("left right size margin")
    max_i32 = 2**31 - 1
    fits = And(
        between(left, -(2**31), max_i32),
        between(right, left, max_i32),
        between(size, 0, max_i32),
        size <= right - left,
        between(margin, 0, max_i32),
    )
    free = right - left - size
    pad = If(margin < free / 2, margin, free / 2)
    lo, hi = left + pad, right - size - pad
    prove(
        "work-area symmetric margin and clamped bounds",
        fits,
        And(
            left <= lo,
            lo <= hi,
            hi + size <= right,
            Or(pad == margin, 2 * (pad + 1) > free),
        ),
    )
    dx, dy = Ints("dx dy")
    prove(
        "half-open pixel Manhattan distance never overflows u64",
        And(between(dx, 0, 2**32 - 1), between(dy, 0, 2**32 - 1)),
        between(dx + dy, 0, 2**64 - 1),
    )


if __name__ == "__main__":
    check_pins()
    check_index()
    check_queue()
    check_geometry()
