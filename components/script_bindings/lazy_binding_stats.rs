/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Counters for `JSDomStub` materialization, used by the lazy-binding regression tests.
//!
//! They are thread-local: each script thread (each pipeline) has its own counts, so a page
//! never observes materializations performed for another pipeline's realm.
#![cfg(all(feature = "js-quickjs", feature = "lazy-binding"))]

#[cfg(feature = "materialize_stats")]
use std::cell::Cell;

/// Whether this build collects materialization counters.
#[inline]
pub const fn enabled() -> bool {
    cfg!(feature = "materialize_stats")
}

/// Accumulated materialization counters for the current script thread.
#[cfg(feature = "materialize_stats")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Every call to `Reflector::materialize_if_needed`, including no-ops on objects that were
    /// already materialized (or are proxies).
    pub calls: u64,
    /// Calls that actually turned a `JSDomStub` into a real `JSObject`.
    pub materialized: u64,
}

#[cfg(feature = "materialize_stats")]
thread_local! {
    static STATS: Cell<Stats> = const { Cell::new(Stats { calls: 0, materialized: 0 }) };
}

#[cfg(feature = "materialize_stats")]
#[inline]
pub(crate) fn record_call() {
    STATS.with(|stats| {
        let mut value = stats.get();
        value.calls = value.calls.wrapping_add(1);
        stats.set(value);
    });
}

#[cfg(feature = "materialize_stats")]
#[inline]
pub(crate) fn record_materialized() {
    STATS.with(|stats| {
        let mut value = stats.get();
        value.materialized = value.materialized.wrapping_add(1);
        stats.set(value);
    });
}

#[cfg(feature = "materialize_stats")]
pub fn stats() -> Stats {
    STATS.with(Cell::get)
}

#[cfg(feature = "materialize_stats")]
pub fn reset() {
    STATS.with(|stats| stats.set(Stats::default()));
}
