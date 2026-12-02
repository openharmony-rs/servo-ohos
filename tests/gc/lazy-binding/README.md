# QuickJS lazy-binding tests

Build from the repository root with the `materialize_stats` Cargo feature before running the full suite or the functional materialization counter tests.

```sh
./mach build --release --js-engine quickjs --features materialize_stats
bash tests/gc/lazy-binding/run.sh
```

The runners default to `target/release/servoshell`. Pass `--binary PATH` to use another QuickJS build.

- `functional/run.sh` checks materialization and GC behavior. Its counter assertions require `materialize_stats`. The runner enables `dom_testutils_enabled` through `resources/wpt-prefs.json` to expose `window.runtime`.
- `runtime/run.sh` checks that disabling `dom_testutils_enabled` hides `window.runtime`. It can run independently with any QuickJS build.
- `memory/run.sh` checks heap and pool statistics. It can run independently with any QuickJS build. See the [memory test documentation](memory/README.md).

With `dom_testutils_enabled` enabled and `materialize_stats` disabled, calling `runtime.materialize_count()`, `runtime.materialize_calls()`, or `runtime.reset_materialize_stats()` logs an error and returns `undefined`. Enable the feature at build time.
