#[cfg(feature = "alloc")]
use alloc::borrow::Cow;
#[cfg(feature = "alloc")]
use alloc::string::String;
#[cfg(feature = "alloc")]
use core::convert::Infallible;

#[cfg(feature = "alloc")]
use crate::DecodeError;

#[cfg(feature = "alloc")]
use super::{contains_nonascii, decode_into_string, Utf8Cursor, USIZE_SIZE};

use super::Entry;

/// Table for incomplete codepages: a niche-packed [`Option<Entry>`](Option) per
/// byte (`None` = undefined). [`Entry`](super::Entry) wraps a `NonZeroU32`, so
/// `Option<Entry>` is four bytes with `None` represented as the all-zero `u32` —
/// the read is a single load and the `None` check a test for zero.
pub(crate) type Table = [Option<Entry>; 256];

// The single-load decode relies on `Option<Entry>` niche-packing into four bytes
// (`None` == all-zero `u32`); guaranteed by `Entry` wrapping a `NonZeroU32`.
const _: () = assert!(core::mem::size_of::<Option<Entry>>() == 4);

#[cfg(feature = "alloc")]
#[inline(always)]
pub(crate) fn decode_helper<'a>(
    table: &Table,
    bytes: &'a [u8],
    fallback: Option<char>,
) -> Result<Cow<'a, str>, DecodeError> {
    let fallback: Option<Entry> = fallback.map(Entry::from_char);
    if bytes.is_ascii() {
        let s = unsafe { core::str::from_utf8_unchecked(bytes) };
        return Ok(s.into());
    }

    match fallback {
        None => decode_checked_slow(table, bytes).map(Cow::Owned),
        Some(fb) => Ok(decode_fallback_slow(table, bytes, fb).into()),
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
            decode_body_checked(table, bytes, cursor)
        })
    }
}

/// Out-of-line fallback decoder (`decode_lossy_fallback`), infallible.
#[cfg(feature = "alloc")]
#[inline(never)]
fn decode_fallback_slow(table: &Table, bytes: &[u8], fb: Entry) -> String {
    let Ok(s) = unsafe {
        decode_into_string::<Infallible>(bytes.len(), |mut cursor| {
            decode_body_fallback(table, bytes, &mut cursor, fb);
            Ok(cursor)
        })
    };
    s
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
    let fallback: Option<Entry> = fallback.map(Entry::from_char);
    if bytes.is_empty() {
        return Ok(Cow::Borrowed(""));
    }
    match fallback {
        None => decode_non_ascii_checked_slow(table, bytes).map(Cow::Owned),
        Some(fb) => Ok(decode_non_ascii_fallback_slow(table, bytes, fb).into()),
    }
}

#[cfg(feature = "alloc")]
#[inline(never)]
fn decode_non_ascii_checked_slow(table: &Table, bytes: &[u8]) -> Result<String, DecodeError> {
    unsafe {
        decode_into_string(bytes.len(), |cursor| {
            decode_dense_bytes_checked(table, bytes.as_ptr(), bytes.len(), cursor)
        })
    }
}

#[cfg(feature = "alloc")]
#[inline(never)]
fn decode_non_ascii_fallback_slow(table: &Table, bytes: &[u8], fb: Entry) -> String {
    let Ok(s) = unsafe {
        decode_into_string::<Infallible>(bytes.len(), |mut cursor| {
            for &b in bytes {
                cursor.push_entry(table[b as usize].unwrap_or(fb));
            }
            Ok(cursor)
        })
    };
    s
}

/// Strict checked decode of a non-empty slice containing at least one non-ASCII
/// byte. Takes and returns `Utf8Cursor` by value so `dst` stays in a register.
///
/// # Safety
/// `cursor` must have at least `src.len() * 3 + 1` bytes of capacity remaining.
#[cfg(all(feature = "alloc", target_arch = "x86_64"))]
#[inline(always)]
unsafe fn decode_body_checked(
    table: &Table,
    src: &[u8],
    mut cursor: Utf8Cursor,
) -> Result<Utf8Cursor, DecodeError> {
    use super::{mask_is_dense_64, nonascii_mask_64};

    let len = src.len();
    let ptr = src.as_ptr();
    let mut i = 0usize;

    while i + 96 <= len {
        let mut mask = nonascii_mask_64(ptr.add(i));
        if mask == 0 {
            cursor.copy_ascii_64(ptr.add(i));
        } else if !mask_is_dense_64(mask) {
            let mut pos = 0usize;
            while mask != 0 {
                let bit = mask.trailing_zeros() as usize;
                let b = *ptr.add(i + bit);
                match table[b as usize] {
                    Some(entry) => {
                        cursor.copy_ascii_run_up_to_64(ptr.add(i + pos), bit - pos);
                        cursor.push_entry(entry);
                    }
                    None => {
                        return Err(DecodeError {
                            position: i + bit,
                            value: b,
                        });
                    }
                }
                pos = bit + 1;
                mask &= mask - 1;
            }
            cursor.copy_ascii_run_up_to_64(ptr.add(i + pos), 64 - pos);
        } else {
            cursor =
                decode_dense_bytes_checked(table, ptr.add(i), 64, cursor).map_err(|mut e| {
                    e.position += i;
                    e
                })?;
        }
        i += 64;
    }

    decode_dense_bytes_checked(table, ptr.add(i), len - i, cursor).map_err(|mut e| {
        e.position += i;
        e
    })
}

#[cfg(all(feature = "alloc", not(target_arch = "x86_64")))]
#[inline(always)]
unsafe fn decode_body_checked(
    table: &Table,
    src: &[u8],
    mut cursor: Utf8Cursor,
) -> Result<Utf8Cursor, DecodeError> {
    let mut iter = src.chunks_exact(USIZE_SIZE);
    for (i, chunk) in (&mut iter).enumerate() {
        let chunk: &[u8; USIZE_SIZE] = chunk.try_into().unwrap();
        let word = usize::from_ne_bytes(*chunk);
        if contains_nonascii(word) {
            cursor = decode_dense_bytes_checked(table, chunk.as_ptr(), USIZE_SIZE, cursor)
                .map_err(|mut e| {
                    e.position += i * USIZE_SIZE;
                    e
                })?;
        } else {
            cursor.push_ascii_word(word);
        }
    }
    let rem = iter.remainder();
    let rem_base = src.len() - rem.len();
    decode_dense_bytes_checked(table, rem.as_ptr(), rem.len(), cursor).map_err(|mut e| {
        e.position += rem_base;
        e
    })
}

/// Infallible custom-fallback decode (`decode_lossy_fallback`), using the
/// portable word-at-a-time ASCII fast path.
#[cfg(feature = "alloc")]
#[inline(always)]
unsafe fn decode_body_fallback(table: &Table, src: &[u8], cursor: &mut Utf8Cursor, fb: Entry) {
    let mut iter = src.chunks_exact(USIZE_SIZE);
    for chunk in &mut iter {
        let chunk: &[u8; USIZE_SIZE] = chunk.try_into().unwrap();
        let word = usize::from_ne_bytes(*chunk);
        if contains_nonascii(word) {
            for &b in chunk {
                cursor.push_entry(table[b as usize].unwrap_or(fb));
            }
        } else {
            cursor.push_ascii_word(word);
        }
    }
    for &b in iter.remainder() {
        cursor.push_entry(table[b as usize].unwrap_or(fb));
    }
}

#[cfg(feature = "alloc")]
#[inline(always)]
unsafe fn decode_one_checked(
    table: &Table,
    b: u8,
    pos: usize,
    cursor: &mut Utf8Cursor,
) -> Result<(), DecodeError> {
    match table[b as usize] {
        Some(entry) => {
            cursor.push_entry(entry);
            Ok(())
        }
        None => Err(DecodeError {
            position: pos,
            value: b,
        }),
    }
}

/// Tight 8-byte-unrolled checked dense decoder. Takes and returns `Utf8Cursor`
/// by value so `dst` never spills to memory on `Err` paths.
///
/// # Safety
/// - `src` must be valid for `count` readable bytes.
/// - `cursor` must have at least `count * 3 + 1` bytes of capacity remaining.
#[cfg(feature = "alloc")]
#[inline(always)]
unsafe fn decode_dense_bytes_checked(
    table: &Table,
    src: *const u8,
    count: usize,
    mut cursor: Utf8Cursor,
) -> Result<Utf8Cursor, DecodeError> {
    let mut k = 0usize;
    while k + 8 <= count {
        decode_one_checked(table, *src.add(k), k, &mut cursor)?;
        decode_one_checked(table, *src.add(k + 1), k + 1, &mut cursor)?;
        decode_one_checked(table, *src.add(k + 2), k + 2, &mut cursor)?;
        decode_one_checked(table, *src.add(k + 3), k + 3, &mut cursor)?;
        decode_one_checked(table, *src.add(k + 4), k + 4, &mut cursor)?;
        decode_one_checked(table, *src.add(k + 5), k + 5, &mut cursor)?;
        decode_one_checked(table, *src.add(k + 6), k + 6, &mut cursor)?;
        decode_one_checked(table, *src.add(k + 7), k + 7, &mut cursor)?;
        k += 8;
    }
    while k < count {
        decode_one_checked(table, *src.add(k), k, &mut cursor)?;
        k += 1;
    }
    Ok(cursor)
}
