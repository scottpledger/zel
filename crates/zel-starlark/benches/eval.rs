//! Benchmarks for Starlark lexing, parsing and evaluation on representative workloads.
//!
//! Run with `cargo bench -p zel-starlark --bench eval`.

use criterion::{criterion_group, criterion_main, Criterion};
use std::hint::black_box;
use std::time::{Duration, Instant};
use zel_starlark::EvalContext;

const LOOP_ARITH: &str = "\
def f(n):
    t = 0
    for i in range(n):
        t += i * 2 + 1
    return t
r = f(2000)
";

const COMPREHENSIONS: &str = "\
xs = [i * i for i in range(500)]
d = {str(i): i for i in range(200) if i % 3 == 0}
s = sorted([k for k in d], key = len)
t = 0
for v in d.values():
    t += v
";

const STRINGS: &str = "\
parts = []
for i in range(200):
    parts.append(\"item_%d:%s\" % (i, \"x\" * (i % 7)))
joined = \",\".join(parts)
n = len(joined.split(\",\"))
u = joined.upper().replace(\"ITEM\", \"it\")
";

const CALLS: &str = "\
def add(a, b = 1, *rest, **kw):
    return a + b + len(rest) + len(kw)
t = 0
for i in range(500):
    t += add(i)
    t += add(i, 2, 3, k = 4)
";

const BUILD_LIKE: &str = "\
def cc_lib(name, srcs = [], deps = [], copts = []):
    return struct(name = name, srcs = srcs, deps = deps, copts = copts)
rules = []
for i in range(150):
    rules.append(cc_lib(
        name = \"lib%d\" % i,
        srcs = [\"src%d_%d.cc\" % (i, j) for j in range(4)],
        deps = [\":lib%d\" % (i - 1)] if i else [],
        copts = [\"-O2\", \"-Wall\"],
    ))
names = [r.name for r in rules]
";

fn eval(c: &mut Criterion) {
    let mut group = c.benchmark_group("starlark_eval");
    for (name, src) in [
        ("loop_arith", LOOP_ARITH),
        ("comprehensions", COMPREHENSIONS),
        ("strings", STRINGS),
        ("calls", CALLS),
        ("build_like", BUILD_LIKE),
    ] {
        group.bench_function(name, |b| {
            // Programs that define functions leave a module <-> function cycle behind. The
            // server reclaims those with the cycle collector, so run it after each iteration,
            // outside the timed region, to keep earlier iterations from skewing later ones.
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    let start = Instant::now();
                    let mut ctx = EvalContext::default();
                    ctx.eval_str(black_box(src)).unwrap();
                    drop(black_box(ctx));
                    total += start.elapsed();
                    zel_starlark::gc::collect_unreachable_modules();
                }
                total
            })
        });
    }
    group.bench_function("context_setup", |b| b.iter(EvalContext::default));
    group.finish();
}

criterion_group!(benches, eval);
criterion_main!(benches);
