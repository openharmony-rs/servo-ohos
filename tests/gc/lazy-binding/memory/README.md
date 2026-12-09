# Lazy binding memory tests

These tests cover stub creation by the parser, materialization when JavaScript accesses nodes, reclamation after subtree removal, and reclamation when closing the window destroys the runtime.

## Test pages

- [00-MB.counts](00-MB.counts.html) checks that repeated calls to `MB.counts()`, including samples before and after a call to `drain_pool_gc()`, produce no net increase in the `JSObject` count.
- [01-static-rainbow](01-static-rainbow.html.in) checks that a large static DOM allocates mostly `JSDomStub` objects. The runner expands the template into static HTML under the Git-ignored `.generated/` directory. The test checks the stub count range, the ratio of stubs to JSObjects, and the structure sizes on the current 64-bit build.
- [02-create-element](02-create-element.html) checks that each call to `document.createElement()` returns one JSObject and leaves the stub count and size near baseline. After removing the child nodes, dropping JavaScript references, flushing layout, and running GC, the test checks that both counts and sizes return to near baseline.
- [03-parser-insertadjacenthtml](03-parser-insertadjacenthtml.html) checks that the parser creates a stub per element and that accessing the first child adds a JSObject and reduces the stub count. Each round clears the subtree, drops the reference to the queried node, and runs GC in a later task to check that counts and sizes return to near baseline.
- [04-mixed](04-mixed.html) starts with a static subtree, then adds nodes created by JavaScript, parser-created stubs, and one parser-created node materialized by a query. The test checks both counts, then removes the dynamically added nodes and runs GC. Both counts should return to near baseline while the static subtree stays in place.
- [05-root-object-children-stubs](05-root-object-children-stubs.html) parses a subtree and accesses only its root. The test checks the changes in both counts and byte totals and verifies that the children remain stubs. After removing the subtree and running GC, it checks that the counts return to near baseline and uses a `WeakRef` to verify that the root JSObject was reclaimed.
- [06-createElement-very-basic](06-createElement-very-basic.html) checks the counts after each call to `createElement()`. Each new node adds one JSObject, and the JSDomStub count stays at baseline.
- [07-shutdown-reclamation](07-shutdown-reclamation.html) creates 256 parser-created nodes and 256 JavaScript-created nodes in one container. The CSV check verifies that both counts rise by at least 256, then return to near baseline after the container is cleared, layout is flushed, and GC runs in a later task. The page also runs the same shutdown checks as the other tests.

## Shutdown checks for every page

When the CSV includes `runtime_id`, [check_stats.py](check_stats.py) verifies that every sample for a page has the same ID, which combines the process ID and the runtime creation sequence number. It then checks the stages in the `phase` column. The first seven pages each record one `page` sample. Page 07 records two additional samples, one before allocation and one after.

- `page → before_drain` compares counts taken before `window.close()` and after runtime destruction begins, before draining the pool. The stub count may decrease by up to 4 and the JSObject count by up to 16. Both tolerances are empirical.
- `after_drain` requires the Rust autorelease pool's `pool_count` and `pool_size` to be zero.
- `after_shutdown_gc` requires `dom_stub_count` and `dom_stub_size` to fall by at least 90% from their positive `after_drain` values. This phase also records the JSObject count.
- `after_force_free` requires `dom_stub_count`, `dom_stub_size`, and `obj_count` to be zero after `gc_free_all()` returns and before the runtime is freed.

## Coverage and remaining gaps

The suite covers all five planned creation scenarios. Page 01 covers the large static page, and pages 02–05 check reclamation after removing dynamically created nodes. Every page closes its window and checks runtime destruction.

1. **Heap and pool changes during creation.** Page 01 checks object structure sizes. The CSV records `memory_used_size`, `malloc_size`, and pool metrics. The current tests assert that the pool reaches zero after the shutdown drain. Additional checks could bound overall heap size on page 01, check pool counts and bytes at key stages on pages 02–05, and check object size changes in the mixed scenario on page 04.
2. **Reclamation after removal.** Pages 02–05 verify that counts return to near baseline after removing nodes, dropping references, and calling `drain_pool_gc()`. A separate test for automatic GC could sample after removal and before any explicit GC.
3. **Dynamic nodes still attached at shutdown.** Pages 02–05 and 07 check what remains in the runtime after removing dynamic nodes. A test could keep a large set of dynamic nodes attached until `window.close()`. To check whether their JSObjects are reclaimed before forced cleanup, it could track those objects or check the `after_shutdown_gc` JSObject count against a validated baseline.
4. **Sensitivity of the pre-shutdown tolerances.** Unrelated objects can affect the `page → before_drain` differences, which are limited to 4 stubs and 16 JSObjects. If normal shutdown exceeds those limits, check when the samples are taken and what happens during shutdown before adjusting the thresholds.

## Running the tests and inspecting the CSV

Run from the repository root with a QuickJS build that enables stub allocation. The runner
uses `target/release/servoshell` by default. Use `--binary PATH` to specify another build.

```sh
./mach build --release --js-engine quickjs --features alloc_stub,js/lazy-binding
```

On the current 64-bit build, the engine counts 48 bytes per `JSDomStub` and
64 bytes per `JSObject`. These sizes exclude allocation headers, Rust `ObjectData`, and reserved slot storage.

```sh
bash tests/gc/lazy-binding/memory/run.sh -x --verbose
bash tests/gc/lazy-binding/memory/run.sh -x --filter 07
```

[run.sh](run.sh) prints the results directory. Pass `-x` to keep the CSV and log for each page. The runner normally removes the directory on exit.
