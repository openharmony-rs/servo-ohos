/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Messages between script and the persistent JavaScript bytecode cache.
//!
//! Each script event loop gets its own [`CodeCacheClient`] from the constellation. The process
//! that owns the cache adds the event loop's site to every request it receives through that
//! client, so a content process can only read and write the entries of its own site.
//!
//! The site is that of the URL the event loop was created for. A navigation that is redirected
//! to another site stays in its event loop, so with content processes script only uses the cache
//! for documents of the event loop's site ([`site_key`]). That keeps the document of another
//! site away from the entries, but not a process that such a document has compromised: that
//! needs the constellation to move a cross-site redirect to another event loop.
//!
//! The cache handles a client's stores, uses and evictions in the order it sent them. A lookup is
//! answered without waiting for those, so it may not see a store sent just before it yet.

use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{GenericCallback, GenericSender, GenericSharedMemory};
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::pub_domains::Site;

/// The part of an entry's key that script chooses. The site of the event loop is added by the
/// process that owns the cache.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct CodeCacheKey {
    /// The top-level site of the document that loads the script.
    pub top_level_site: String,
    /// The exact filename the script is compiled with, which SpiderMonkey stores in the stencil.
    pub filename: String,
}

/// Everything a cached stencil must match before script may use it for a fetched script.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CodeCacheValidation {
    /// SHA-256 of the response body, as fetched.
    pub body_hash: [u8; 32],
    pub body_length: u64,
    /// The name of the encoding the body was decoded with.
    pub encoding: String,
    /// A hash of the compile options that went into the stencil.
    pub options_fingerprint: u64,
}

/// A stored stencil.
#[derive(Debug, Deserialize, Serialize)]
pub struct CodeCacheEntry {
    /// Identifies this entry for [`CodeCacheRequest::Used`] and [`CodeCacheRequest::Evict`].
    pub entry_id: u64,
    pub validation: CodeCacheValidation,
    /// The stencil, as `JS::EncodeStencil` wrote it.
    pub stencil: GenericSharedMemory,
}

/// The answer to [`CodeCacheRequest::Lookup`].
#[derive(Debug, Deserialize, Serialize)]
pub enum CodeCacheLookup {
    /// A stored entry. Script must compare its validation with the script it fetched.
    Hit(CodeCacheEntry),
    /// No entry. `produce` says whether the cache wants the script's stencil.
    Miss { produce: bool },
}

/// The reply to a lookup, with the generation of the cache it was answered in. A store carries
/// the generation back, so that a stencil encoded across a clear is dropped.
#[derive(Debug, Deserialize, Serialize)]
pub struct CodeCacheLookupReply {
    pub generation: u64,
    /// The size of the largest stencil the cache stores.
    pub max_size: u64,
    pub lookup: CodeCacheLookup,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum CodeCacheRequest {
    Lookup {
        key: CodeCacheKey,
        reply: GenericSender<CodeCacheLookupReply>,
    },
    Store {
        key: CodeCacheKey,
        validation: CodeCacheValidation,
        stencil: GenericSharedMemory,
        /// The generation of the lookup that asked for this stencil.
        generation: u64,
    },
    /// Script decoded and ran the entry.
    Used { key: CodeCacheKey, entry_id: u64 },
    /// Script could not use the entry; remove it unless it was replaced since.
    Evict { key: CodeCacheKey, entry_id: u64 },
    /// The script may no longer be stored; remove its entry if there is one.
    Forget { key: CodeCacheKey },
}

/// The handle through which a script event loop reaches the cache.
pub type CodeCacheClient = GenericCallback<CodeCacheRequest>;

/// A script event loop's client, with the site the cache files its requests under.
#[derive(Clone, Deserialize, Serialize)]
pub struct SiteCodeCacheClient {
    /// The [`site_key`] of the URL the event loop was created for.
    pub site: String,
    pub client: CodeCacheClient,
}

/// The [site](https://html.spec.whatwg.org/multipage/#site) of `origin` as the cache names it:
/// its scheme and registrable domain. Opaque origins have none.
pub fn site_key(origin: &ImmutableOrigin) -> Option<String> {
    match Site::from_origin(origin) {
        Site::Tuple { scheme, host } => Some(format!("{scheme}://{host}")),
        Site::Opaque(_) => None,
    }
}

/// The site the cache files a top-level document of `url` under when its origin is opaque because
/// of its scheme, if that scheme is `file` or one of the comma-separated `schemes`:
/// `<scheme>://<host>`. Such documents (local files, an embedder's pages) have no site, but their
/// scripts' entries are checked against the script's body like all others. A URL whose origin is
/// not opaque has no such site, whatever `schemes` lists.
pub fn local_site_key(url: &ServoUrl, schemes: &str) -> Option<String> {
    let listed = url.scheme() == "file" ||
        schemes
            .split(',')
            .any(|scheme| scheme.trim() == url.scheme());
    (listed && !url.origin().is_tuple())
        .then(|| format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default()))
}

/// The side of the cache that the constellation uses.
pub trait CodeCacheProvider: Send {
    /// The client for the script event loop `writer`, whose documents all belong to `site`.
    fn client(&self, site: String, writer: u64) -> Option<CodeCacheClient>;
    /// The event loop `writer` crashed: forget what it stored in this session.
    fn drop_written_by(&self, writer: u64);
}

/// A description of a stored entry, for embedders and tests.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CodeCacheEntryInfo {
    /// The site of the event loop that stored the entry, and the only one that can read it.
    pub site: String,
    pub top_level_site: String,
    pub filename: String,
    /// The size of the entry on disk.
    pub size: u64,
    /// How often script used the entry in this session.
    pub uses: u64,
}
