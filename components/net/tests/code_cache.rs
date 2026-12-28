/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fs;
use std::path::{Path, PathBuf};

use net::code_cache::{CodeCacheStore, Limits, LookupMode, WriteStrategy};
use net_traits::code_cache::{
    CodeCacheClient, CodeCacheKey, CodeCacheLookup, CodeCacheLookupReply, CodeCacheRequest,
    CodeCacheValidation, local_site_key, site_key,
};
use servo_base::generic_channel::{self, GenericSharedMemory};
use servo_url::ServoUrl;

const STAMP: &[u8] = b"build-1";

fn open(dir: &Path, stamp: &[u8], limits: Limits, strategy: WriteStrategy) -> CodeCacheStore {
    open_with_lookups(dir, stamp, limits, strategy, LookupMode::OnCaller)
}

fn open_with_lookups(
    dir: &Path,
    stamp: &[u8],
    limits: Limits,
    strategy: WriteStrategy,
    lookup_mode: LookupMode,
) -> CodeCacheStore {
    CodeCacheStore::open(
        dir.to_owned(),
        stamp.to_vec(),
        limits,
        strategy,
        lookup_mode,
    )
    .unwrap()
}

fn open_default(dir: &Path) -> CodeCacheStore {
    open(
        dir,
        STAMP,
        Limits::for_budget(1 << 20),
        WriteStrategy::FirstUse,
    )
}

fn key(filename: &str) -> CodeCacheKey {
    CodeCacheKey {
        top_level_site: "https://example.com".into(),
        filename: filename.into(),
    }
}

fn validation(fill: u8) -> CodeCacheValidation {
    CodeCacheValidation {
        body_hash: [fill; 32],
        body_length: 1234,
        encoding: "UTF-8".into(),
        options_fingerprint: 42,
    }
}

fn lookup(client: &CodeCacheClient, key: &CodeCacheKey) -> CodeCacheLookupReply {
    let (sender, receiver) = generic_channel::channel().unwrap();
    client
        .send(CodeCacheRequest::Lookup {
            key: key.clone(),
            reply: sender,
        })
        .unwrap();
    receiver.recv().unwrap()
}

fn store(client: &CodeCacheClient, key: &CodeCacheKey, stencil: &[u8], generation: u64) {
    client
        .send(CodeCacheRequest::Store {
            key: key.clone(),
            validation: validation(7),
            stencil: GenericSharedMemory::from_bytes(stencil),
            generation,
        })
        .unwrap();
}

/// Looks up `key`, stores `stencil` for it under the generation of that lookup, and waits until
/// the cache has written it: lookups are answered at once, ahead of earlier stores and evictions.
fn put(
    store_handle: &CodeCacheStore,
    client: &CodeCacheClient,
    key: &CodeCacheKey,
    stencil: &[u8],
) {
    let generation = lookup(client, key).generation;
    store(client, key, stencil, generation);
    store_handle.entries();
}

fn hit(client: &CodeCacheClient, key: &CodeCacheKey) -> Option<(u64, Vec<u8>)> {
    match lookup(client, key).lookup {
        CodeCacheLookup::Hit(entry) => {
            assert_eq!(entry.validation, validation(7));
            Some((entry.entry_id, entry.stencil.to_vec()))
        },
        CodeCacheLookup::Miss { .. } => None,
    }
}

fn entry_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "jsc"))
        .collect();
    files.sort();
    files
}

#[test]
fn test_code_cache_round_trip_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_default(dir.path());
    let client = cache.client("example.com".into(), 1).unwrap();
    let a = key("https://example.com/a.js");

    assert!(matches!(
        lookup(&client, &a).lookup,
        CodeCacheLookup::Miss { produce: true }
    ));
    put(&cache, &client, &a, b"stencil bytes");
    let (entry_id, stencil) = hit(&client, &a).expect("stored entry");
    assert_eq!(stencil, b"stencil bytes");

    client
        .send(CodeCacheRequest::Used {
            key: a.clone(),
            entry_id,
        })
        .unwrap();
    let entries = cache.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].uses, 1);
    assert_eq!(entries[0].site, "example.com");
    assert_eq!(entries[0].filename, "https://example.com/a.js");

    drop((client, cache));
    let cache = open_default(dir.path());
    let client = cache.client("example.com".into(), 2).unwrap();
    assert_eq!(
        hit(&client, &a).map(|(_, stencil)| stencil).as_deref(),
        Some(&b"stencil bytes"[..])
    );
}

#[test]
fn test_code_cache_new_build_starts_empty() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_default(dir.path());
    let client = cache.client("example.com".into(), 1).unwrap();
    put(
        &cache,
        &client,
        &key("https://example.com/a.js"),
        b"old build",
    );
    drop((client, cache));

    let cache = open(
        dir.path(),
        b"build-2",
        Limits::for_budget(1 << 20),
        WriteStrategy::FirstUse,
    );
    assert!(cache.entries().is_empty());
    assert!(entry_files(dir.path()).is_empty());
}

#[test]
fn test_code_cache_rejects_damaged_entries() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_default(dir.path());
    let client = cache.client("example.com".into(), 1).unwrap();
    let a = key("https://example.com/a.js");
    let b = key("https://example.com/b.js");
    put(&cache, &client, &a, &[1; 100]);
    put(&cache, &client, &b, &[2; 100]);
    let files = entry_files(dir.path());
    assert_eq!(files.len(), 2);

    // A flipped byte in the stencil.
    let mut bytes = fs::read(&files[0]).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs::write(&files[0], &bytes).unwrap();
    // Another stencil of the same length under a valid header.
    let other = fs::read(&files[1]).unwrap();
    let mut spliced = fs::read(&files[1]).unwrap();
    let tail = other.len() - 132;
    spliced[tail..tail + 100].copy_from_slice(&[9; 100]);
    fs::write(&files[1], &spliced).unwrap();

    assert!(hit(&client, &a).is_none());
    assert!(hit(&client, &b).is_none());
    assert!(entry_files(dir.path()).is_empty());
}

#[test]
fn test_code_cache_scan_drops_truncated_and_stray_files() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_default(dir.path());
    let client = cache.client("example.com".into(), 1).unwrap();
    let a = key("https://example.com/a.js");
    let b = key("https://example.com/b.js");
    put(&cache, &client, &a, &[1; 5000]);
    put(&cache, &client, &b, &[2; 5000]);
    drop((client, cache));

    let files = entry_files(dir.path());
    let bytes = fs::read(&files[0]).unwrap();
    fs::write(&files[0], &bytes[..bytes.len() - 4096]).unwrap();
    fs::write(dir.path().join("stray.jsc"), b"SVJC").unwrap();
    fs::write(dir.path().join("half-written.jsc.tmp"), b"SVJ").unwrap();
    fs::write(dir.path().join("empty.jsc"), b"").unwrap();

    let cache = open_default(dir.path());
    assert_eq!(cache.entries().len(), 1);
    assert_eq!(entry_files(dir.path()), vec![files[1].clone()]);
    assert!(!dir.path().join("half-written.jsc.tmp").exists());
}

#[test]
fn test_code_cache_scan_drops_entries_with_damaged_lengths() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_default(dir.path());
    let client = cache.client("example.com".into(), 1).unwrap();
    let a = key("https://example.com/a.js");
    let b = key("https://example.com/b.js");
    let c = key("https://example.com/c.js");
    put(&cache, &client, &a, &[1; 5000]);
    put(&cache, &client, &b, &[2; 5000]);
    put(&cache, &client, &c, &[3; 5000]);
    drop((client, cache));

    let files = entry_files(dir.path());
    // The length of the header's fields, which the scan must not trust before it has compared it
    // with the size of the file.
    let mut bytes = fs::read(&files[0]).unwrap();
    bytes[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    fs::write(&files[0], &bytes).unwrap();
    // The length of the stencil is the last field of the header.
    let mut bytes = fs::read(&files[1]).unwrap();
    let fields_end = 12 + u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    bytes[fields_end - 8..fields_end].copy_from_slice(&u64::MAX.to_le_bytes());
    fs::write(&files[1], &bytes).unwrap();

    let cache = open_default(dir.path());
    assert_eq!(cache.entries().len(), 1);
    assert_eq!(entry_files(dir.path()), vec![files[2].clone()]);
}

#[test]
fn test_code_cache_reader_thread_answers_like_the_caller() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits::for_budget(1 << 20);
    let cache = open_with_lookups(
        dir.path(),
        STAMP,
        limits,
        WriteStrategy::SecondUse,
        LookupMode::OnReaderThread,
    );
    let client = cache.client("example.com".into(), 1).unwrap();
    let a = key("https://example.com/a.js");

    // Misses, which the reader thread never sees, follow the write strategy.
    let first = lookup(&client, &a);
    assert!(matches!(
        first.lookup,
        CodeCacheLookup::Miss { produce: false }
    ));
    assert_eq!(first.max_size, limits.entry_size);
    put(&cache, &client, &a, b"stencil");
    assert_eq!(hit(&client, &a).unwrap().1, b"stencil");

    // An entry that the index names and the reader thread cannot use is a miss, and is removed.
    let files = entry_files(dir.path());
    let mut bytes = fs::read(&files[0]).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    fs::write(&files[0], &bytes).unwrap();
    assert!(hit(&client, &a).is_none());
    assert!(entry_files(dir.path()).is_empty());
    assert!(cache.entries().is_empty());
}

#[test]
fn test_code_cache_survives_its_directory_being_removed() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("code-cache");
    let cache = open_default(&cache_dir);
    let client = cache.client("example.com".into(), 1).unwrap();
    let a = key("https://example.com/a.js");
    put(&cache, &client, &a, b"first");

    fs::remove_dir_all(&cache_dir).unwrap();
    assert!(hit(&client, &a).is_none());
    put(&cache, &client, &a, b"second");
    assert_eq!(hit(&client, &a).unwrap().1, b"second");
    assert_eq!(fs::read(cache_dir.join("stamp")).unwrap(), STAMP);
}

#[test]
fn test_code_cache_evicts_least_recently_used_within_budget() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits {
        budget: 3 * 1200,
        entry_size: 1500,
        entries: 10,
    };
    let cache = open(dir.path(), STAMP, limits, WriteStrategy::FirstUse);
    let client = cache.client("example.com".into(), 1).unwrap();
    let keys: Vec<_> = (0..4)
        .map(|i| key(&format!("https://example.com/{i}.js")))
        .collect();
    for key in &keys[..3] {
        put(&cache, &client, key, &[0; 1000]);
    }
    // Using the first entry makes the second the least recently used one.
    assert!(hit(&client, &keys[0]).is_some());
    put(&cache, &client, &keys[3], &[0; 1000]);
    assert!(hit(&client, &keys[0]).is_some());
    assert!(hit(&client, &keys[1]).is_none());
    assert!(hit(&client, &keys[2]).is_some());
    assert!(hit(&client, &keys[3]).is_some());

    // An entry above the per-entry limit is not written.
    put(
        &cache,
        &client,
        &key("https://example.com/big.js"),
        &[0; 2000],
    );
    assert!(hit(&client, &key("https://example.com/big.js")).is_none());
}

#[test]
fn test_code_cache_entry_count_limit() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits {
        budget: 1 << 20,
        entry_size: 1 << 20,
        entries: 2,
    };
    let cache = open(dir.path(), STAMP, limits, WriteStrategy::FirstUse);
    let client = cache.client("example.com".into(), 1).unwrap();
    for i in 0..3 {
        put(
            &cache,
            &client,
            &key(&format!("https://example.com/{i}.js")),
            b"x",
        );
    }
    assert_eq!(cache.entries().len(), 2);
    assert!(hit(&client, &key("https://example.com/0.js")).is_none());
}

#[test]
fn test_code_cache_clear_drops_stencils_encoded_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_default(dir.path());
    let client = cache.client("example.com".into(), 1).unwrap();
    let a = key("https://example.com/a.js");
    let before_clear = lookup(&client, &a).generation;
    cache.clear();
    store(&client, &a, b"encoded before the clear", before_clear);
    assert!(cache.entries().is_empty());
    assert!(hit(&client, &a).is_none());

    put(&cache, &client, &a, b"after");
    assert!(hit(&client, &a).is_some());
    cache.clear();
    assert!(cache.entries().is_empty());
    assert!(entry_files(dir.path()).is_empty());
}

#[test]
fn test_code_cache_evict_spares_a_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_default(dir.path());
    let client = cache.client("example.com".into(), 1).unwrap();
    let a = key("https://example.com/a.js");
    put(&cache, &client, &a, b"first");
    let (first_id, _) = hit(&client, &a).unwrap();
    put(&cache, &client, &a, b"second");
    client
        .send(CodeCacheRequest::Evict {
            key: a.clone(),
            entry_id: first_id,
        })
        .unwrap();
    cache.entries();
    assert_eq!(hit(&client, &a).unwrap().1, b"second");

    let (second_id, _) = hit(&client, &a).unwrap();
    client
        .send(CodeCacheRequest::Evict {
            key: a.clone(),
            entry_id: second_id,
        })
        .unwrap();
    cache.entries();
    assert!(hit(&client, &a).is_none());
}

#[test]
fn test_code_cache_forgets_the_entry_of_its_own_site_only() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_default(dir.path());
    let client = cache.client("https://example.com".into(), 1).unwrap();
    let other = cache.client("https://other.example".into(), 2).unwrap();
    let a = key("https://example.com/a.js");
    put(&cache, &client, &a, b"stencil");

    other
        .send(CodeCacheRequest::Forget { key: a.clone() })
        .unwrap();
    cache.entries();
    assert!(hit(&client, &a).is_some());

    client
        .send(CodeCacheRequest::Forget { key: a.clone() })
        .unwrap();
    assert!(cache.entries().is_empty());
    assert!(hit(&client, &a).is_none());
    assert!(entry_files(dir.path()).is_empty());
}

#[test]
fn test_code_cache_site_key_has_the_scheme_and_registrable_domain() {
    let site = |url: &str| site_key(&ServoUrl::parse(url).unwrap().origin());
    assert_eq!(
        site("https://www.example.com:8443/a?b#c").as_deref(),
        Some("https://example.com")
    );
    assert_eq!(
        site("http://www.example.com/").as_deref(),
        Some("http://example.com")
    );
    assert_eq!(
        site("http://127.0.0.1:8000/").as_deref(),
        Some("http://127.0.0.1")
    );
    assert_eq!(site("data:text/html,x"), None);
}

#[test]
fn test_code_cache_local_site_key_is_for_listed_schemes_with_an_opaque_origin() {
    let site = |url: &str, schemes: &str| local_site_key(&ServoUrl::parse(url).unwrap(), schemes);
    assert_eq!(site("file:///a/b.html?c#d", "").as_deref(), Some("file://"));
    assert_eq!(
        site("app://pages/index.html", "other, app").as_deref(),
        Some("app://pages")
    );
    assert_eq!(site("app:index.html", "app").as_deref(), Some("app://"));
    assert_eq!(site("app://pages/index.html", ""), None);
    assert_eq!(site("app://pages/index.html", "application"), None);
    assert_eq!(site("https://example.com/", "https"), None);
}

#[test]
fn test_code_cache_entries_are_locked_to_the_writing_site() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_default(dir.path());
    let site_a = cache.client("a.example".into(), 1).unwrap();
    let site_b = cache.client("b.example".into(), 2).unwrap();
    let script = key("https://cdn.example/lib.js");
    put(&cache, &site_a, &script, b"written by a");
    let (entry_id, _) = hit(&site_a, &script).unwrap();

    assert!(hit(&site_b, &script).is_none());
    site_b
        .send(CodeCacheRequest::Evict {
            key: script.clone(),
            entry_id,
        })
        .unwrap();
    site_b
        .send(CodeCacheRequest::Used {
            key: script.clone(),
            entry_id,
        })
        .unwrap();
    assert_eq!(hit(&site_a, &script).unwrap().1, b"written by a");
    assert_eq!(cache.entries()[0].uses, 0);

    put(&cache, &site_b, &script, b"written by b");
    assert_eq!(hit(&site_a, &script).unwrap().1, b"written by a");
    assert_eq!(hit(&site_b, &script).unwrap().1, b"written by b");
    assert_eq!(cache.entries().len(), 2);
}

#[test]
fn test_code_cache_drops_entries_of_a_crashed_writer() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open_default(dir.path());
    let first = cache.client("a.example".into(), 1).unwrap();
    let second = cache.client("a.example".into(), 2).unwrap();
    put(&cache, &first, &key("https://a.example/1.js"), b"one");
    put(&cache, &second, &key("https://a.example/2.js"), b"two");
    cache.drop_written_by(1);
    let entries = cache.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].filename, "https://a.example/2.js");
}

#[test]
fn test_code_cache_second_use_strategy() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open(
        dir.path(),
        STAMP,
        Limits::for_budget(1 << 20),
        WriteStrategy::SecondUse,
    );
    let client = cache.client("example.com".into(), 1).unwrap();
    let a = key("https://example.com/a.js");
    assert!(matches!(
        lookup(&client, &a).lookup,
        CodeCacheLookup::Miss { produce: false }
    ));
    assert!(matches!(
        lookup(&client, &a).lookup,
        CodeCacheLookup::Miss { produce: true }
    ));
}
