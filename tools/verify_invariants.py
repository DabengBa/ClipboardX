"""用 z3-solver 检查索引、置顶、队列和几何的整数模型。运行时无需此工具。"""

from z3 import And, If, Implies, Ints, Not, Or, Solver, sat, unsat


def prove(name, assumptions, claim):
    solver = Solver()
    solver.add(assumptions)
    if solver.check() != sat:
        raise RuntimeError(f"{name} 的前提不满足")
    solver.add(Not(claim))
    result = solver.check()
    if result != unsat:
        raise RuntimeError((name, result, solver.model() if result == sat else solver.reason_unknown()))
    print(f"通过 {name}")


def between(x, low, high):
    return And(low <= x, x <= high)


def check_pins():
    # Dense input and a clamped target. Injections into equal-size finite sets are bijections.
    n, old, new, x, y = Ints("n old new x y")
    valid = And(1 <= n, n < 2**63 - 1)

    def moved(i):
        return If(i == old, new,
                  If(And(old < i, i <= new), i - 1,
                     If(And(new <= i, i < old), i + 1, i)))

    def inserted(i):
        return If(i >= new, i + 1, i)

    def deleted(i):
        return If(i > old, i - 1, i)

    pair = And(valid, 1 <= x, x < y, y <= n)
    move = And(valid, between(old, 1, n), between(new, 1, n))
    prove("置顶移动范围和目标", And(move, between(x, 1, n)),
          And(between(moved(x), 1, n), moved(old) == new))
    prove("置顶移动无碰撞", And(pair, move), moved(x) != moved(y))
    prove("置顶插入留出唯一槽位", And(valid, between(new, 1, n + 1), between(x, 1, n)),
          And(between(inserted(x), 1, n + 1), inserted(x) != new))
    prove("置顶插入保序", And(pair, between(new, 1, n + 1)), inserted(x) < inserted(y))
    prove("取消置顶范围", And(valid, between(old, 1, n), between(x, 1, n), x != old),
          between(deleted(x), 1, n - 1))
    prove("取消置顶保序", And(pair, between(old, 1, n), x != old, y != old),
          deleted(x) < deleted(y))


def check_index():
    n, hole, x, y = Ints("n hole x y")
    valid = And(n >= 1, between(hole, 0, n - 1))
    retained = And(valid, between(x, 0, n - 1), x != hole)
    remap = lambda i: If(i == n - 1, hole, i)
    prove("交换删除范围", retained, between(remap(x), 0, n - 2))
    prove("交换删除无碰撞", And(retained, between(y, 0, n - 1), y != hole, y != x),
          remap(x) != remap(y))
    protected, cap, rank = Ints("protected cap rank")
    keep = If(protected > cap, protected, cap)
    prove("分区保留全部受保护项",
          And(cap >= 0, between(protected, 0, n), between(rank, 0, protected - 1)),
          And(rank < keep, Implies(keep > cap, keep == protected)))
    # All cold rows are unpinned. Timestamp ties are broken by descending ID.
    t, i, u, j, v, k = Ints("t i u j v k")
    after = lambda a, b, c, d: Or(a < c, And(a == c, b < d))
    prove("已覆盖页面的末项严格先于冷记录",
          And(Not(after(u, j, t, i)), after(u, j, v, k)), after(t, i, v, k))


def check_queue():
    n, c, cap, a, b = Ints("n c cap a b")
    valid = And(between(c, 0, n), n <= cap)
    prove("满队列回收后可追加", And(valid, n == cap, c > 0), between(n - c + 1, 1, cap))
    prove("稳定过滤保留待贴数量", And(valid, between(a, 0, c), between(b, 0, n - c)),
          And(between(c - a, 0, n - a - b), n - a - b - (c - a) == n - c - b))


def check_geometry():
    left, right, size, margin = Ints("left right size margin")
    max_i32 = 2**31 - 1
    fits = And(between(left, -2**31, max_i32), between(right, left, max_i32),
               between(size, 0, max_i32), size <= right - left, between(margin, 0, max_i32))
    free = right - left - size
    pad = If(margin < free / 2, margin, free / 2)
    lo, hi = left + pad, right - size - pad
    prove("工作区最大对称边距与坐标范围", fits,
          And(left <= lo, lo <= hi, hi + size <= right, Or(pad == margin, 2 * (pad + 1) > free)))
    dx, dy = Ints("dx dy")
    prove("半开矩形像素曼哈顿距离不会溢出", And(between(dx, 0, 2**32-1), between(dy, 0, 2**32-1)),
          between(dx + dy, 0, 2**64-1))


if __name__ == "__main__":
    check_pins()
    check_index()
    check_queue()
    check_geometry()
