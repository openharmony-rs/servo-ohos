# QuickJS lazy-binding tests

`./mach build --js-engine quickjs` selects the pinned shim and enables
Servo's `js-quickjs` feature. Add these features for the build you need.

| Configuration | Additional features |
| --- | --- |
| Eager allocation | None |
| Eager allocation with lazy-binding checks | `lazy-binding,js/lazy-binding` |
| Eager allocation with the Rust stub check disabled | `lazy-binding,js/lazy-binding,js/is_js_dom_stub_always_false` |
| Lazy allocation | `alloc_stub,js/lazy-binding` |
| Lazy allocation with stub-check call counters | `alloc_stub,js/lazy-binding,js/stub_check_count` |
| Lazy allocation with materialization counters | `alloc_stub,materialize_stats,js/lazy-binding` |

`alloc_stub` and `materialize_stats` each enable Servo's `lazy-binding`
feature. `js/lazy-binding` enables the separate shim feature.

`js/is_js_dom_stub_always_false` keeps the lazy-binding framework compiled
and makes the Rust `JS_IsDomStub` predicate return false. Use it with eager
allocation. To record stub-check calls, run the counting build with
`CHECK_COUNT_CSV=/path/to/stub-checks.csv`. The shim writes call counts grouped
by source location when the process exits.

In count mode, `perf/compare.py` multiplies each mapped caller's count by its
instruction cost from the reference disassembly. The case summary reports the
median of those per-run sums and the largest number of unmapped calls in any
run. The caller summary includes the weight used at each location. Use
`compare.py --report-only RUN_DIR` to regenerate both summaries from saved counts.

Use the lazy allocation build with materialization counters for the full suite.

```sh
./mach build --release --js-engine quickjs --features alloc_stub,materialize_stats,js/lazy-binding
bash tests/gc/lazy-binding/run.sh
```

The runners default to `target/release/servoshell`. Pass `--binary PATH` to use another QuickJS build.

- `functional/run.sh` checks materialization and GC behavior. Its assertions require `alloc_stub` and `materialize_stats`. The runner enables `dom_testutils_enabled` through `resources/wpt-prefs.json` to expose `window.runtime`.
- `runtime/run.sh` checks that disabling `dom_testutils_enabled` hides `window.runtime`. It can run independently with any QuickJS build.
- `memory/run.sh` checks heap and pool statistics. Run it with `alloc_stub,js/lazy-binding`. See the [memory test documentation](memory/README.md).

With `dom_testutils_enabled` enabled and `materialize_stats` disabled, calling `runtime.materialize_count()`, `runtime.materialize_calls()`, or `runtime.reset_materialize_stats()` logs an error and returns `undefined`. Enable the feature at build time.
