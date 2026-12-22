/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The file format of one cache entry.
//!
//! ```text
//! "SVJC", format version: u32, header length: u32
//! header: build stamp, site, top-level site, filename, body hash, body length, encoding,
//!         options fingerprint, entry id, stencil length
//! zero padding up to a multiple of 4
//! stencil (SpiderMonkey's XDR, which must start 4-byte aligned)
//! CRC-32 of everything above: u32
//! ```
//!
//! SpiderMonkey's decoder trusts its input, so nothing is handed to it unless the whole record,
//! checksum included, checks out. The checksum guards against damaged files, not against someone
//! who can write to the cache directory, so it need not be a cryptographic digest, and a CRC is
//! checked at memory speed for entries of tens of megabytes.

use std::io::Read;

use net_traits::code_cache::{CodeCacheKey, CodeCacheValidation};

const MAGIC: &[u8; 4] = b"SVJC";
const FORMAT_VERSION: u32 = 2;
const PREFIX_LENGTH: usize = 12;
pub(crate) const CHECKSUM_LENGTH: usize = 4;

/// What an entry's header records.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EntryHeader {
    pub stamp: Vec<u8>,
    pub site: String,
    pub key: CodeCacheKey,
    pub validation: CodeCacheValidation,
    pub entry_id: u64,
    pub stencil_length: u64,
}

/// Serializes an entry.
pub(crate) fn encode(header: &EntryHeader, stencil: &[u8]) -> Vec<u8> {
    let mut fields = Vec::new();
    put_bytes(&mut fields, &header.stamp);
    put_bytes(&mut fields, header.site.as_bytes());
    put_bytes(&mut fields, header.key.top_level_site.as_bytes());
    put_bytes(&mut fields, header.key.filename.as_bytes());
    fields.extend_from_slice(&header.validation.body_hash);
    fields.extend_from_slice(&header.validation.body_length.to_le_bytes());
    put_bytes(&mut fields, header.validation.encoding.as_bytes());
    fields.extend_from_slice(&header.validation.options_fingerprint.to_le_bytes());
    fields.extend_from_slice(&header.entry_id.to_le_bytes());
    fields.extend_from_slice(&(stencil.len() as u64).to_le_bytes());

    let mut bytes =
        Vec::with_capacity(PREFIX_LENGTH + fields.len() + 3 + stencil.len() + CHECKSUM_LENGTH);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    bytes.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&fields);
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    bytes.extend_from_slice(stencil);
    let checksum = crc32fast::hash(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    bytes
}

/// Parses the header at the start of `bytes`, which may be a prefix of the entry. Returns the
/// header and the offset of the stencil, or `None` if the prefix is malformed or too short.
pub(crate) fn decode_header(bytes: &[u8]) -> Option<(EntryHeader, usize)> {
    if bytes.len() < PREFIX_LENGTH || &bytes[..4] != MAGIC {
        return None;
    }
    if u32::from_le_bytes(bytes[4..8].try_into().ok()?) != FORMAT_VERSION {
        return None;
    }
    let fields_length = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
    let fields_end = PREFIX_LENGTH.checked_add(fields_length)?;
    let mut reader = Reader(bytes.get(PREFIX_LENGTH..fields_end)?);
    let stamp = reader.bytes()?.to_vec();
    let site = reader.string()?;
    let top_level_site = reader.string()?;
    let filename = reader.string()?;
    let body_hash = reader.take(32)?.try_into().ok()?;
    let body_length = reader.u64()?;
    let encoding = reader.string()?;
    let options_fingerprint = reader.u64()?;
    let entry_id = reader.u64()?;
    let stencil_length = reader.u64()?;
    if !reader.0.is_empty() {
        return None;
    }
    let header = EntryHeader {
        stamp,
        site,
        key: CodeCacheKey {
            top_level_site,
            filename,
        },
        validation: CodeCacheValidation {
            body_hash,
            body_length,
            encoding,
            options_fingerprint,
        },
        entry_id,
        stencil_length,
    };
    Some((header, fields_end.next_multiple_of(4)))
}

/// The length of the header and padding of an entry whose first bytes are `bytes`, if they are
/// long enough to tell.
pub(crate) fn header_length(bytes: &[u8]) -> Option<usize> {
    let fields_length = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?) as usize;
    PREFIX_LENGTH
        .checked_add(fields_length)
        .map(|end| end.next_multiple_of(4))
}

/// Reads a complete entry of `length` bytes from `file`, checks it, and returns its header and
/// its stencil, which is read straight into a buffer of its own: stencils are tens of megabytes.
pub(crate) fn read(file: &mut impl Read, length: u64) -> Option<(EntryHeader, Vec<u8>)> {
    let mut head = vec![0; PREFIX_LENGTH];
    file.read_exact(&mut head).ok()?;
    let header_length = header_length(&head)?;
    if header_length as u64 > length {
        return None;
    }
    head.resize(header_length, 0);
    file.read_exact(&mut head[PREFIX_LENGTH..]).ok()?;
    let (header, stencil_start) = decode_header(&head)?;
    let stencil_length = usize::try_from(header.stencil_length).ok()?;
    if length !=
        (stencil_start as u64)
            .checked_add(header.stencil_length)?
            .checked_add(CHECKSUM_LENGTH as u64)?
    {
        return None;
    }
    let mut stencil = vec![0; stencil_length];
    file.read_exact(&mut stencil).ok()?;
    let mut checksum = [0; CHECKSUM_LENGTH];
    file.read_exact(&mut checksum).ok()?;
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&head);
    hasher.update(&stencil);
    if hasher.finalize().to_le_bytes() != checksum {
        return None;
    }
    Some((header, stencil))
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        if self.0.len() < length {
            return None;
        }
        let (taken, rest) = self.0.split_at(length);
        self.0 = rest;
        Some(taken)
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let length = u32::from_le_bytes(self.take(4)?.try_into().ok()?) as usize;
        self.take(length)
    }

    fn string(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?.to_vec()).ok()
    }
}
