/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Identifies the running build, for data that only the exact same code may read back.

use std::sync::LazyLock;

static BUILD_ID: LazyLock<Option<Vec<u8>>> = LazyLock::new(read_build_id);

/// The GNU build id of the binary that contains Servo, if it has one. The linker derives it from
/// the linked code, so every change to Servo or to the libraries linked into it, SpiderMonkey
/// included, produces a different one.
pub fn build_id() -> Option<&'static [u8]> {
    BUILD_ID.as_deref()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[expect(unsafe_code)]
fn read_build_id() -> Option<Vec<u8>> {
    use std::ffi::{c_int, c_void};

    use libc::{PT_LOAD, PT_NOTE, dl_iterate_phdr, dl_phdr_info, size_t};

    struct Search {
        address: usize,
        build_id: Option<Vec<u8>>,
    }

    unsafe extern "C" fn visit(info: *mut dl_phdr_info, _: size_t, data: *mut c_void) -> c_int {
        // SAFETY: `dl_iterate_phdr` passes a valid `info` for the duration of the call, and
        // `data` is the `Search` passed below, which outlives the iteration.
        let (info, search) = unsafe { (&*info, &mut *(data as *mut Search)) };
        let base = info.dlpi_addr as usize;
        // SAFETY: `dlpi_phdr` points to `dlpi_phnum` program headers of a loaded object.
        let headers =
            unsafe { std::slice::from_raw_parts(info.dlpi_phdr, info.dlpi_phnum as usize) };
        let contains_address = headers.iter().any(|header| {
            let start = base + header.p_vaddr as usize;
            header.p_type == PT_LOAD &&
                (start..start + header.p_memsz as usize).contains(&search.address)
        });
        if !contains_address {
            return 0;
        }
        for header in headers.iter().filter(|header| header.p_type == PT_NOTE) {
            // SAFETY: a note segment of a loaded object stays mapped while the object is loaded,
            // which Servo's own binary is for the life of the process.
            let notes = unsafe {
                std::slice::from_raw_parts(
                    (base + header.p_vaddr as usize) as *const u8,
                    header.p_memsz as usize,
                )
            };
            if let Some(id) = find_gnu_build_id(notes, header.p_align as usize) {
                search.build_id = Some(id.to_vec());
                break;
            }
        }
        1
    }

    let mut search = Search {
        address: read_build_id as fn() -> Option<Vec<u8>> as usize,
        build_id: None,
    };
    // SAFETY: `visit` only reads the headers it is given, and `search` lives across the call.
    unsafe { dl_iterate_phdr(Some(visit), &mut search as *mut Search as *mut c_void) };
    search.build_id.filter(|id| !id.is_empty())
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn read_build_id() -> Option<Vec<u8>> {
    None
}

/// Finds the `NT_GNU_BUILD_ID` note in the contents of a `PT_NOTE` segment whose entries are
/// padded to `alignment` bytes (4, or 8 for some 64-bit segments).
fn find_gnu_build_id(mut notes: &[u8], alignment: usize) -> Option<&[u8]> {
    const NT_GNU_BUILD_ID: usize = 3;
    let alignment = alignment.max(4);
    let pad = |size: usize| size.next_multiple_of(alignment);
    while notes.len() >= 12 {
        let word = |offset: usize| {
            u32::from_ne_bytes(notes[offset..offset + 4].try_into().unwrap()) as usize
        };
        let (name_size, description_size, kind) = (word(0), word(4), word(8));
        let description_start = 12 + pad(name_size);
        let next = description_start.checked_add(pad(description_size))?;
        if next > notes.len() {
            return None;
        }
        if kind == NT_GNU_BUILD_ID && notes[12..12 + name_size] == *b"GNU\0" {
            return Some(&notes[description_start..description_start + description_size]);
        }
        notes = &notes[next..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::find_gnu_build_id;

    fn note(name: &[u8], kind: u32, description: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(name.len() as u32).to_ne_bytes());
        bytes.extend_from_slice(&(description.len() as u32).to_ne_bytes());
        bytes.extend_from_slice(&kind.to_ne_bytes());
        bytes.extend_from_slice(name);
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        bytes.extend_from_slice(description);
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        bytes
    }

    #[test]
    fn finds_the_build_id_among_other_notes() {
        let mut notes = note(b"GNU\0", 1, &[0, 0, 0, 0, 3, 0, 0, 0]);
        notes.extend(note(b"Go\0\0", 3, b"not-gnu"));
        notes.extend(note(b"GNU\0", 3, &[0xde, 0xad, 0xbe, 0xef, 0x01]));
        assert_eq!(
            find_gnu_build_id(&notes, 4),
            Some(&[0xde, 0xad, 0xbe, 0xef, 0x01][..])
        );
    }

    #[test]
    fn rejects_truncated_notes() {
        let notes = note(b"GNU\0", 3, &[1; 20]);
        assert_eq!(find_gnu_build_id(&notes[..notes.len() - 4], 4), None);
        assert_eq!(find_gnu_build_id(&[], 4), None);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn the_test_binary_has_a_build_id() {
        // Linkers on these platforms emit a build id unless told not to.
        assert!(super::build_id().is_some_and(|id| id.len() >= 8));
    }
}
