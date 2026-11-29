#[cfg(feature = "alloc")]
use alloc::borrow::Cow;
#[cfg(feature = "alloc")]
use alloc::string::String;
#[cfg(feature = "alloc")]
use core::convert::Infallible;

use super::Entry;
#[cfg(all(feature = "alloc", not(target_arch = "x86_64")))]
use super::{contains_nonascii, USIZE_SIZE};
#[cfg(feature = "alloc")]
use super::{decode_into_string, Utf8Cursor};

pub(crate) type Table = [Entry; 256];

#[cfg(feature = "alloc")]
#[inline(always)]
pub(crate) fn decode_helper<'a>(table: &Table, src: &'a [u8]) -> Cow<'a, str> {
    if src.is_ascii() {
        let s = unsafe { core::str::from_utf8_unchecked(src) };
        return s.into();
    }
    decode_slow(table, src).into()
}

/// Out-of-line slow path shared by all complete/lossy codepages. Keeping it
/// out-of-line ensures the pure-ASCII fast path stays tiny with no stack-buffer
/// prologue, and avoids monomorphizing the full decoder per codepage.
#[cfg(feature = "alloc")]
#[inline(never)]
fn decode_slow(table: &Table, src: &[u8]) -> String {
    let Ok(s) = unsafe {
        decode_into_string::<Infallible>(src.len(), |mut cursor| {
            decode_body(table, src, &mut cursor);
            Ok(cursor)
        })
    };
    s
}

/// Same as `decode_helper`, but has no optimizations for ASCII.
/// Needed by CP864 and EBCDIC codepages.
#[cfg(feature = "alloc")]
#[inline(always)]
pub(crate) fn decode_helper_non_ascii<'a>(table: &Table, bytes: &'a [u8]) -> Cow<'a, str> {
    if bytes.is_empty() {
        return Cow::Borrowed("");
    }
    decode_non_ascii_slow(table, bytes).into()
}

#[cfg(feature = "alloc")]
#[inline(never)]
fn decode_non_ascii_slow(table: &Table, bytes: &[u8]) -> String {
    let Ok(s) = unsafe {
        decode_into_string::<Infallible>(bytes.len(), |mut cursor| {
            decode_dense_bytes(table, bytes.as_ptr(), bytes.len(), &mut cursor);
            Ok(cursor)
        })
    };
    s
}

/// Decode a non-empty slice containing at least one non-ASCII byte.
///
/// # Safety
/// `cursor` must have at least `src.len() * 3 + 1` bytes of capacity remaining.
#[cfg(all(feature = "alloc", target_arch = "x86_64"))]
#[inline(always)]
unsafe fn decode_body(table: &Table, src: &[u8], cursor: &mut Utf8Cursor) {
    use super::{mask_is_dense_64, nonascii_mask_64};

    let len = src.len();
    let ptr = src.as_ptr();
    let mut i = 0usize;

    // Main 64-byte loop: requires 96 bytes remaining so every 32-byte (and rare
    // 64-byte) overlapping ASCII copy from `ptr.add(i + pos)` stays strictly
    // within `src` and leaves >= 96 bytes of cursor slack.
    while i + 96 <= len {
        let mut mask = nonascii_mask_64(ptr.add(i));
        if mask == 0 {
            cursor.copy_ascii_64(ptr.add(i));
        } else if !mask_is_dense_64(mask) {
            let mut pos = 0usize;
            while mask != 0 {
                let bit = mask.trailing_zeros() as usize;
                cursor.copy_ascii_run_up_to_64(ptr.add(i + pos), bit - pos);
                cursor.push_entry(table[*ptr.add(i + bit) as usize]);
                pos = bit + 1;
                mask &= mask - 1;
            }
            cursor.copy_ascii_run_up_to_64(ptr.add(i + pos), 64 - pos);
        } else {
            decode_dense_bytes(table, ptr.add(i), 64, cursor);
        }
        i += 64;
    }

    decode_dense_bytes(table, ptr.add(i), len - i, cursor);
}

#[cfg(all(feature = "alloc", not(target_arch = "x86_64")))]
#[inline(always)]
unsafe fn decode_body(table: &Table, src: &[u8], cursor: &mut Utf8Cursor) {
    let mut iter = src.chunks_exact(USIZE_SIZE);
    for chunk in &mut iter {
        let chunk: &[u8; USIZE_SIZE] = chunk.try_into().unwrap();
        let word = usize::from_ne_bytes(*chunk);
        if contains_nonascii(word) {
            for &b in chunk {
                cursor.push_entry(table[b as usize]);
            }
        } else {
            cursor.push_ascii_word(word);
        }
    }
    for &b in iter.remainder() {
        cursor.push_entry(table[b as usize]);
    }
}

/// Tight 8-byte-unrolled dense decoder.
///
/// # Safety
/// - `src` must be valid for `count` readable bytes.
/// - `cursor` must have at least `count * 3 + 1` bytes of capacity remaining.
#[cfg(feature = "alloc")]
#[inline(always)]
unsafe fn decode_dense_bytes(table: &Table, src: *const u8, count: usize, cursor: &mut Utf8Cursor) {
    let mut k = 0usize;
    while k + 8 <= count {
        cursor.push_entry(table[*src.add(k) as usize]);
        cursor.push_entry(table[*src.add(k + 1) as usize]);
        cursor.push_entry(table[*src.add(k + 2) as usize]);
        cursor.push_entry(table[*src.add(k + 3) as usize]);
        cursor.push_entry(table[*src.add(k + 4) as usize]);
        cursor.push_entry(table[*src.add(k + 5) as usize]);
        cursor.push_entry(table[*src.add(k + 6) as usize]);
        cursor.push_entry(table[*src.add(k + 7) as usize]);
        k += 8;
    }
    while k < count {
        cursor.push_entry(table[*src.add(k) as usize]);
        k += 1;
    }
}
