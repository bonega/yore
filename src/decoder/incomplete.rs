#[cfg(feature = "alloc")]
use alloc::borrow::Cow;
#[cfg(feature = "alloc")]
use alloc::string::String;
#[cfg(feature = "alloc")]
use core::convert::Infallible;

#[cfg(feature = "alloc")]
use crate::DecodeError;

use super::Entry;
#[cfg(feature = "alloc")]
use super::{decode_body, decode_dense_bytes, decode_into_string, DecodeTable};

/// Table for incomplete codepages: a niche-packed [`Option<Entry>`](Option) per
/// byte (`None` = undefined). [`Entry`](super::Entry) wraps a `NonZeroU32`, so
/// `Option<Entry>` is four bytes with `None` represented as the all-zero `u32` —
/// the read is a single load and the `None` check a test for zero.
pub(crate) type Table = [Option<Entry>; 256];

// The single-load decode relies on `Option<Entry>` niche-packing into four bytes
// (`None` == all-zero `u32`); guaranteed by `Entry` wrapping a `NonZeroU32`.
const _: () = assert!(core::mem::size_of::<Option<Entry>>() == 4);

#[cfg(feature = "alloc")]
#[derive(Copy, Clone)]
struct CheckedLookup<'a>(&'a Table);

#[cfg(feature = "alloc")]
impl DecodeTable for CheckedLookup<'_> {
    type Error = DecodeError;

    #[inline(always)]
    fn lookup(self, b: u8, pos: usize) -> Result<Entry, DecodeError> {
        self.0[b as usize].ok_or(DecodeError {
            position: pos,
            value: b,
        })
    }
}

#[cfg(feature = "alloc")]
#[derive(Copy, Clone)]
struct FallbackLookup<'a>(&'a Table, Entry);

#[cfg(feature = "alloc")]
impl DecodeTable for FallbackLookup<'_> {
    type Error = Infallible;

    #[inline(always)]
    fn lookup(self, b: u8, _pos: usize) -> Result<Entry, Infallible> {
        Ok(self.0[b as usize].unwrap_or(self.1))
    }
}

#[cfg(feature = "alloc")]
#[inline(always)]
pub(crate) fn decode_helper<'a>(
    table: &Table,
    bytes: &'a [u8],
    fallback: Option<char>,
) -> Result<Cow<'a, str>, DecodeError> {
    if bytes.is_ascii() {
        let s = unsafe { core::str::from_utf8_unchecked(bytes) };
        return Ok(s.into());
    }

    match fallback {
        None => decode_checked_slow(table, bytes).map(Cow::Owned),
        Some(fb) if (fb as u32) < 0x10000 => {
            Ok(decode_fallback_slow(table, bytes, Entry::from_char(fb)).into())
        }
        Some(fb) => Ok(decode_fallback_4byte_slow(table, bytes, fb).into()),
    }
}

/// Out-of-line strict (checked) decoder shared across all incomplete codepages.
/// No `fallback` parameter means zero `cmove` in the hot loop; taking
/// `Utf8Cursor` by value keeps `dst` in a register across `Result` returns.
#[cfg(feature = "alloc")]
#[inline(never)]
fn decode_checked_slow(table: &Table, bytes: &[u8]) -> Result<String, DecodeError> {
    unsafe {
        decode_into_string(bytes.len(), |cursor| {
            decode_body(CheckedLookup(table), bytes, cursor)
        })
    }
}

/// Out-of-line fallback decoder (`decode_lossy_fallback`), infallible for BMP
/// fallback characters (1..=3 UTF-8 bytes).
#[cfg(feature = "alloc")]
#[inline(never)]
fn decode_fallback_slow(table: &Table, bytes: &[u8], fb: Entry) -> String {
    let Ok(s) = unsafe {
        decode_into_string(bytes.len(), |cursor| {
            decode_body(FallbackLookup(table, fb), bytes, cursor)
        })
    };
    s
}

/// Cold fallback decoder for supplementary-plane fallback characters (`>= U+10000`,
/// 4 UTF-8 bytes), which do not fit in a 3-byte [`Entry`].
#[cfg(feature = "alloc")]
#[cold]
#[inline(never)]
fn decode_fallback_4byte_slow(table: &Table, bytes: &[u8], fb: char) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        match table[b as usize] {
            Some(entry) => out.push(entry.to_char()),
            None => out.push(fb),
        }
    }
    out
}

/// Same as `decode_helper`, but has no optimizations for ASCII.
/// Needed by CP864 and EBCDIC codepages.
#[cfg(feature = "alloc")]
#[inline(always)]
pub(crate) fn decode_helper_non_ascii<'a>(
    table: &Table,
    bytes: &'a [u8],
    fallback: Option<char>,
) -> Result<Cow<'a, str>, DecodeError> {
    if bytes.is_empty() {
        return Ok(Cow::Borrowed(""));
    }
    match fallback {
        None => decode_non_ascii_checked_slow(table, bytes).map(Cow::Owned),
        Some(fb) if (fb as u32) < 0x10000 => {
            Ok(decode_non_ascii_fallback_slow(table, bytes, Entry::from_char(fb)).into())
        }
        Some(fb) => Ok(decode_fallback_4byte_slow(table, bytes, fb).into()),
    }
}

#[cfg(feature = "alloc")]
#[inline(never)]
fn decode_non_ascii_checked_slow(table: &Table, bytes: &[u8]) -> Result<String, DecodeError> {
    unsafe {
        decode_into_string(bytes.len(), |cursor| {
            decode_dense_bytes(CheckedLookup(table), bytes.as_ptr(), 0, bytes.len(), cursor)
        })
    }
}

#[cfg(feature = "alloc")]
#[inline(never)]
fn decode_non_ascii_fallback_slow(table: &Table, bytes: &[u8], fb: Entry) -> String {
    let Ok(s) = unsafe {
        decode_into_string(bytes.len(), |cursor| {
            decode_dense_bytes(
                FallbackLookup(table, fb),
                bytes.as_ptr(),
                0,
                bytes.len(),
                cursor,
            )
        })
    };
    s
}
