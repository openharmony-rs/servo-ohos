# QuickJS lazy-binding tests

`./mach build --js-engine quickjs` enables Servo's `js-quickjs` feature.
Select `lazy-binding,js/lazy-binding` to enable the lazy binding paths in
Servo and in the shim while keeping eager allocation. Enable `alloc_stub`
to allocate stubs, and `materialize_stats` to collect thread-local counters.
Both also enable Servo's `lazy-binding` feature.

Build with `alloc_stub` and `materialize_stats` to run the full suite or the
functional materialization counter tests.

```sh
./mach build --release --js-engine quickjs --features alloc_stub,materialize_stats,js/lazy-binding
bash tests/gc/lazy-binding/run.sh
```

The runners default to `target/release/servoshell`. Pass `--binary PATH` to use another QuickJS build.

- `functional/run.sh` checks materialization and GC behavior. Its assertions require `alloc_stub` and `materialize_stats`. The runner enables `dom_testutils_enabled` through `resources/wpt-prefs.json` to expose `window.runtime`.
- `runtime/run.sh` checks that disabling `dom_testutils_enabled` hides `window.runtime`. It can run independently with any QuickJS build.
- `memory/run.sh` checks heap and pool statistics. It can run independently with any QuickJS build. See the [memory test documentation](memory/README.md).

With `dom_testutils_enabled` enabled and `materialize_stats` disabled, calling `runtime.materialize_count()`, `runtime.materialize_calls()`, or `runtime.reset_materialize_stats()` logs an error and returns `undefined`. Enable the feature at build time.
