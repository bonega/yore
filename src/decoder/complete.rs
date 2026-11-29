#[cfg(feature = "alloc")]
use alloc::borrow::Cow;
#[cfg(feature = "alloc")]
use alloc::string::String;
#[cfg(feature = "alloc")]
use core::convert::Infallible;

use super::Entry;
#[cfg(feature = "alloc")]
use super::{decode_body, decode_dense_bytes, decode_into_string, DecodeTable};

pub(crate) type Table = [Entry; 256];

#[cfg(feature = "alloc")]
#[derive(Copy, Clone)]
struct CompleteLookup<'a>(&'a Table);

#[cfg(feature = "alloc")]
impl DecodeTable for CompleteLookup<'_> {
    type Error = Infallible;

    #[inline(always)]
    fn lookup(self, b: u8, _pos: usize) -> Result<Entry, Infallible> {
        Ok(self.0[b as usize])
    }
}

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
        decode_into_string(src.len(), |cursor| {
            decode_body(CompleteLookup(table), src, cursor)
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
        decode_into_string(bytes.len(), |cursor| {
            decode_dense_bytes(
                CompleteLookup(table),
                bytes.as_ptr(),
                0,
                bytes.len(),
                cursor,
            )
        })
    };
    s
}
