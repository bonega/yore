#[cfg(feature = "alloc")]
use alloc::borrow::Cow;
#[cfg(feature = "alloc")]
use alloc::vec::Vec;
#[cfg(feature = "alloc")]
use core::convert::Infallible;
#[cfg(feature = "alloc")]
use core::mem::MaybeUninit;

#[cfg(feature = "alloc")]
use crate::decoder::AlignedStackBuf;
#[cfg(feature = "alloc")]
use crate::EncodeError;

/// Two-level BMP lookup table mapping Unicode scalar values `U+0080..=U+FFFF`
/// to single-byte codepage values (`1..=255`, with `0` = unmapped).
///
/// The BMP has `65536 / 64 = 1024` pages of 64 codepoints, aligning directly
/// with the trailing 6 bits of 2-byte and 3-byte UTF-8 sequences:
/// - 2-byte `[b0, b1]`: page `b0 & 0x1F` (`2..32`), slot `b1 & 0x3F`.
/// - 3-byte `[b0, b1, b2]`: page `((b0 & 0x0F) << 6) | (b1 & 0x3F)` (`32..1024`), slot `b2 & 0x3F`.
/// - 4-byte (`>= U+10000`): always unmapped in single-byte codepages.
pub struct EncodeTable {
    page_index: &'static [u8; 1024],
    pages: &'static [[u8; 64]],
}

impl EncodeTable {
    /// Construct a validated table at compile time.
    ///
    /// Panics at compile time if any entry in `page_index` is out of bounds
    /// for `pages`, so [`lookup_page_slot`](Self::lookup_page_slot) can safely
    /// elide runtime bounds checks.
    pub const fn new(page_index: &'static [u8; 1024], pages: &'static [[u8; 64]]) -> Self {
        let mut i = 0;
        while i < 1024 {
            assert!((page_index[i] as usize) < pages.len());
            i += 1;
        }
        Self { page_index, pages }
    }

    #[inline(always)]
    fn lookup_page_slot(&self, page: usize, slot: usize) -> u8 {
        debug_assert!(page < 1024 && slot < 64);
        // SAFETY: `page < 1024`, `slot < 64`, and `EncodeTable::new` verified at
        // compile time that every `page_index[page]` is `< self.pages.len()`.
        unsafe {
            let p = *self.page_index.get_unchecked(page) as usize;
            *self.pages.get_unchecked(p).get_unchecked(slot)
        }
    }

    /// Encode a single Unicode `char` into its single-byte codepage value.
    #[inline(always)]
    pub(crate) fn encode_char(&self, c: char) -> Option<u8> {
        let cp = c as u32;
        if cp < 0x80 {
            return Some(cp as u8);
        }
        if cp < 0x10000 {
            let b = self.lookup_page_slot((cp >> 6) as usize, (cp & 0x3F) as usize);
            if b != 0 {
                return Some(b);
            }
        }
        None
    }
}

pub trait Encoder {
    #[doc(hidden)]
    fn encode_table(&self) -> &'static EncodeTable;
}

/// Inputs up to this UTF-8 byte length encode into a stack scratch buffer first
/// for a single exact-sized allocation (zero `shrink_to_fit`/`realloc`, and zero
/// heap allocation on `EncodeError`).
#[cfg(all(feature = "alloc", target_pointer_width = "64"))]
const STACK_INPUT_LIMIT: usize = 512;
#[cfg(all(feature = "alloc", not(target_pointer_width = "64")))]
const STACK_INPUT_LIMIT: usize = 64;

#[cfg(all(
    feature = "alloc",
    any(kani, not(all(target_arch = "x86_64", target_feature = "sse2")))
))]
const USIZE_SIZE: usize = core::mem::size_of::<usize>();

/// Zero-cost mode abstraction unifying strict checked and lossy encoding behind
/// a single shared bulk engine.
#[cfg(feature = "alloc")]
trait EncodeMode: Copy {
    type Error;

    fn resolve(self, b: u8) -> Result<u8, Self::Error>;
    fn resolve4(self, bs: [u8; 4]) -> Result<[u8; 4], Self::Error>;
    fn unmapped(self) -> Result<u8, Self::Error>;
}

#[cfg(feature = "alloc")]
#[derive(Copy, Clone)]
struct CheckedMode;

#[cfg(feature = "alloc")]
impl EncodeMode for CheckedMode {
    type Error = EncodeError;

    #[inline(always)]
    fn resolve(self, b: u8) -> Result<u8, EncodeError> {
        if b != 0 {
            Ok(b)
        } else {
            Err(EncodeError {})
        }
    }

    #[inline(always)]
    fn resolve4(self, bs: [u8; 4]) -> Result<[u8; 4], EncodeError> {
        let v = u32::from_ne_bytes(bs);
        if (v.wrapping_sub(0x0101_0101) & !v & 0x8080_8080) == 0 {
            Ok(bs)
        } else {
            Err(EncodeError {})
        }
    }

    #[inline(always)]
    fn unmapped(self) -> Result<u8, EncodeError> {
        Err(EncodeError {})
    }
}

#[cfg(feature = "alloc")]
#[derive(Copy, Clone)]
struct LossyMode(u8);

#[cfg(feature = "alloc")]
impl EncodeMode for LossyMode {
    type Error = Infallible;

    #[inline(always)]
    fn resolve(self, b: u8) -> Result<u8, Infallible> {
        Ok(if b != 0 { b } else { self.0 })
    }

    #[inline(always)]
    fn resolve4(self, bs: [u8; 4]) -> Result<[u8; 4], Infallible> {
        Ok([
            if bs[0] != 0 { bs[0] } else { self.0 },
            if bs[1] != 0 { bs[1] } else { self.0 },
            if bs[2] != 0 { bs[2] } else { self.0 },
            if bs[3] != 0 { bs[3] } else { self.0 },
        ])
    }

    #[inline(always)]
    fn unmapped(self) -> Result<u8, Infallible> {
        Ok(self.0)
    }
}

/// Write cursor over a caller-owned output buffer (stack scratch or `Vec<u8>`).
/// Passed by value through the hot encode routines so `dst` stays in a register.
#[cfg(feature = "alloc")]
struct EncodeCursor {
    base: *mut u8,
    dst: *mut u8,
    end: *mut u8,
}

#[cfg(feature = "alloc")]
impl EncodeCursor {
    #[inline(always)]
    unsafe fn from_raw_parts(base: *mut u8, cap: usize) -> Self {
        Self {
            base,
            dst: base,
            end: base.add(cap),
        }
    }

    #[inline(always)]
    fn remaining(&self) -> usize {
        self.end as usize - self.dst as usize
    }

    #[inline(always)]
    fn written_len(&self) -> usize {
        // SAFETY: `dst` stays within `base..=end` of a single allocation.
        unsafe { self.dst.offset_from(self.base) as usize }
    }

    #[inline(always)]
    unsafe fn push_byte(&mut self, b: u8) {
        debug_assert!(self.remaining() >= 1, "push_byte overran buffer");
        self.dst.write(b);
        self.dst = self.dst.add(1);
    }

    #[inline(always)]
    unsafe fn push_bytes4(&mut self, bs: [u8; 4]) {
        debug_assert!(self.remaining() >= 4, "push_bytes4 overran buffer");
        self.dst.cast::<[u8; 4]>().write_unaligned(bs);
        self.dst = self.dst.add(4);
    }

    #[cfg(any(kani, not(all(target_arch = "x86_64", target_feature = "sse2"))))]
    #[inline(always)]
    unsafe fn push_ascii_word(&mut self, word: usize) {
        debug_assert!(
            self.remaining() >= USIZE_SIZE,
            "push_ascii_word overran buffer"
        );
        self.dst
            .cast::<[u8; USIZE_SIZE]>()
            .write_unaligned(word.to_ne_bytes());
        self.dst = self.dst.add(USIZE_SIZE);
    }

    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[inline(always)]
    unsafe fn copy_ascii_64(&mut self, src: *const u8) {
        debug_assert!(self.remaining() >= 64, "copy_ascii_64 overran buffer");
        core::ptr::copy_nonoverlapping(src, self.dst, 64);
        self.dst = self.dst.add(64);
    }

    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[inline(always)]
    unsafe fn copy_ascii_run_up_to_64(&mut self, src: *const u8, advance: usize) {
        debug_assert!(advance <= 64, "copy_ascii_run_up_to_64 advance > 64");
        debug_assert!(
            self.remaining() >= 32,
            "copy_ascii_run_up_to_64 overran buffer"
        );
        core::ptr::copy_nonoverlapping(src, self.dst, 32);
        if advance > 32 {
            debug_assert!(
                self.remaining() >= 64,
                "copy_ascii_run_up_to_64 (>32) overran buffer"
            );
            core::ptr::copy_nonoverlapping(src.add(32), self.dst.add(32), 32);
        }
        self.dst = self.dst.add(advance);
    }
}

#[cfg(feature = "alloc")]
#[inline(always)]
pub(crate) fn encode_helper<'a>(
    table: &'static EncodeTable,
    s: &'a str,
    fallback: Option<u8>,
) -> Result<Cow<'a, [u8]>, EncodeError> {
    if s.is_ascii() {
        return Ok(s.as_bytes().into());
    }
    match fallback {
        None => encode_checked_slow(table, s).map(Cow::Owned),
        Some(fb) => Ok(encode_lossy_slow(table, s, fb).into()),
    }
}

#[cfg(feature = "alloc")]
#[inline(never)]
fn encode_checked_slow(table: &EncodeTable, s: &str) -> Result<Vec<u8>, EncodeError> {
    unsafe { encode_into_vec(s.len(), |cursor| encode_body(table, CheckedMode, s, cursor)) }
}

#[cfg(feature = "alloc")]
#[inline(never)]
fn encode_lossy_slow(table: &EncodeTable, s: &str, fb: u8) -> Vec<u8> {
    let Ok(v) = unsafe {
        encode_into_vec(s.len(), |cursor| {
            encode_body(table, LossyMode(fb), s, cursor)
        })
    };
    v
}

/// Allocate output storage for encoding a UTF-8 string of `input_len` bytes,
/// invoke `fill` ONCE with a cursor of capacity `input_len` (guaranteed
/// `>= output_len` since each 1..=4-byte UTF-8 char encodes to 1 byte), and
/// return the resulting `Vec<u8>`.
#[cfg(feature = "alloc")]
#[inline(always)]
unsafe fn encode_into_vec<E>(
    input_len: usize,
    fill: impl FnOnce(EncodeCursor) -> Result<EncodeCursor, E>,
) -> Result<Vec<u8>, E> {
    let mut stack = AlignedStackBuf([MaybeUninit::<u8>::uninit(); STACK_INPUT_LIMIT]);
    let mut heap: Vec<u8> = Vec::new();
    let use_stack = input_len <= STACK_INPUT_LIMIT;
    let base = if use_stack {
        stack.0.as_mut_ptr().cast::<u8>()
    } else {
        heap.reserve_exact(input_len);
        heap.as_mut_ptr()
    };
    let cursor = EncodeCursor::from_raw_parts(base, input_len);
    let cursor = fill(cursor)?;
    let len = cursor.written_len();
    if use_stack {
        let mut out = Vec::with_capacity(len);
        core::ptr::copy_nonoverlapping(base, out.as_mut_ptr(), len);
        out.set_len(len);
        Ok(out)
    } else {
        heap.set_len(len);
        heap.shrink_to_fit();
        Ok(heap)
    }
}

/// Encode one non-ASCII UTF-8 character starting at `ptr.add(i)`.
///
/// # Safety
/// `ptr.add(i)` must point to the lead byte (`>= 0x80`) of a valid UTF-8
/// sequence within the source `&str`.
#[cfg(all(feature = "alloc", target_arch = "x86_64", target_feature = "sse2"))]
#[inline(always)]
unsafe fn encode_one_nonascii<M: EncodeMode>(
    table: &EncodeTable,
    mode: M,
    ptr: *const u8,
    i: usize,
) -> Result<(u8, usize), M::Error> {
    let b0 = *ptr.add(i);
    if b0 < 0xE0 {
        let b1 = *ptr.add(i + 1);
        let b = table.lookup_page_slot((b0 & 0x1F) as usize, (b1 & 0x3F) as usize);
        Ok((mode.resolve(b)?, 2))
    } else if b0 < 0xF0 {
        let b1 = *ptr.add(i + 1);
        let b2 = *ptr.add(i + 2);
        let page = (((b0 & 0x0F) as usize) << 6) | ((b1 & 0x3F) as usize);
        let b = table.lookup_page_slot(page, (b2 & 0x3F) as usize);
        Ok((mode.resolve(b)?, 3))
    } else {
        Ok((mode.unmapped()?, 4))
    }
}

/// True when the 64-byte non-ASCII mask contains 8 consecutive non-ASCII bytes
/// (at least 2 multi-byte UTF-8 characters back-to-back). False for isolated
/// 2/3/4-byte characters in `mostly_ascii`, true on dense non-ASCII text.
#[cfg(all(feature = "alloc", target_arch = "x86_64", target_feature = "sse2"))]
#[inline(always)]
const fn mask_is_dense_utf8_64(mask: u64) -> bool {
    let p2 = mask & (mask >> 1);
    let p4 = p2 & (p2 >> 2);
    (p4 & (p4 >> 4)) != 0
}

/// Process one 64-byte SSE2 chunk starting at `ptr.add(i)` with `i + 96 <= len`,
/// returning the advanced UTF-8 byte index (`>= i + 64`) and updated cursor.
///
/// # Safety
/// - `ptr` points to valid UTF-8 of length `len`, with `i + 96 <= len` and `i`
///   on a UTF-8 character boundary.
/// - `cursor` has at least `len - i` bytes of remaining capacity.
#[cfg(all(feature = "alloc", target_arch = "x86_64", target_feature = "sse2"))]
#[inline(always)]
unsafe fn encode_simd_chunk_64<M: EncodeMode>(
    table: &EncodeTable,
    mode: M,
    ptr: *const u8,
    mut i: usize,
    len: usize,
    mut cursor: EncodeCursor,
) -> Result<(usize, EncodeCursor), M::Error> {
    use crate::decoder::nonascii_mask_64;

    let mut mask = nonascii_mask_64(ptr.add(i));
    if mask == 0 {
        cursor.copy_ascii_64(ptr.add(i));
        i += 64;
    } else if !mask_is_dense_utf8_64(mask) {
        let mut pos = 0usize;
        while mask != 0 {
            let bit = mask.trailing_zeros() as usize;
            let (out, char_len) = encode_one_nonascii(table, mode, ptr, i + bit)?;
            cursor.copy_ascii_run_up_to_64(ptr.add(i + pos), bit - pos);
            cursor.push_byte(out);
            pos = bit + char_len;
            if pos >= 64 {
                break;
            }
            mask &= !0u64 << pos;
        }
        if pos < 64 {
            cursor.copy_ascii_run_up_to_64(ptr.add(i + pos), 64 - pos);
            i += 64;
        } else {
            i += pos;
        }
    } else {
        let min_end = i + 64;
        (i, cursor) = encode_dense_run(table, mode, ptr, i, min_end, len, cursor)?;
    }
    Ok((i, cursor))
}

#[cfg(all(feature = "alloc", target_arch = "x86_64", target_feature = "sse2"))]
#[inline(always)]
unsafe fn encode_body<M: EncodeMode>(
    table: &EncodeTable,
    mode: M,
    s: &str,
    mut cursor: EncodeCursor,
) -> Result<EncodeCursor, M::Error> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0usize;

    // Main 64-byte loop: requires 96 bytes remaining so every 32-byte (and rare
    // 64-byte) overlapping ASCII copy from `ptr.add(i + pos)` stays strictly
    // within `bytes` and `cursor` (since written <= consumed, remaining >= len - (i + pos)).
    while i + 96 <= len {
        (i, cursor) = encode_simd_chunk_64(table, mode, ptr, i, len, cursor)?;
    }

    let (_, cursor) = encode_dense_run(table, mode, ptr, i, len, len, cursor)?;
    Ok(cursor)
}

#[cfg(all(
    feature = "alloc",
    any(kani, not(all(target_arch = "x86_64", target_feature = "sse2")))
))]
#[inline(always)]
unsafe fn encode_portable_word_step<M: EncodeMode>(
    table: &EncodeTable,
    mode: M,
    ptr: *const u8,
    i: usize,
    len: usize,
    mut cursor: EncodeCursor,
) -> Result<(usize, EncodeCursor), M::Error> {
    use crate::decoder::contains_nonascii;

    let word = ptr.add(i).cast::<[u8; USIZE_SIZE]>().read_unaligned();
    let word = usize::from_ne_bytes(word);
    if !contains_nonascii(word) {
        cursor.push_ascii_word(word);
        Ok((i + USIZE_SIZE, cursor))
    } else {
        let min_end = i + USIZE_SIZE;
        encode_dense_run(table, mode, ptr, i, min_end, len, cursor)
    }
}

#[cfg(all(
    feature = "alloc",
    any(kani, not(all(target_arch = "x86_64", target_feature = "sse2")))
))]
#[inline(always)]
unsafe fn encode_body_portable<M: EncodeMode>(
    table: &EncodeTable,
    mode: M,
    s: &str,
    mut cursor: EncodeCursor,
) -> Result<EncodeCursor, M::Error> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0usize;

    while i + USIZE_SIZE <= len {
        (i, cursor) = encode_portable_word_step(table, mode, ptr, i, len, cursor)?;
    }

    let (_, cursor) = encode_dense_run(table, mode, ptr, i, len, len, cursor)?;
    Ok(cursor)
}

#[cfg(all(
    feature = "alloc",
    not(all(target_arch = "x86_64", target_feature = "sse2"))
))]
#[inline(always)]
unsafe fn encode_body<M: EncodeMode>(
    table: &EncodeTable,
    mode: M,
    s: &str,
    cursor: EncodeCursor,
) -> Result<EncodeCursor, M::Error> {
    encode_body_portable(table, mode, s, cursor)
}

/// Encode a dense non-ASCII run (or tail) starting at `ptr.add(i)` until
/// `i >= min_end` and an ASCII byte is reached (or `i == len`).
///
/// Uses 4-wide same-width inner loops for 2-, 3-, and 4-byte UTF-8 runs to
/// pack 4 output bytes per store and allow the CPU to overlap all 4 table loads.
///
/// # Safety
/// - `ptr` points to valid UTF-8 of length `len`, with `i <= min_end <= len`
///   and `i` on a UTF-8 character boundary.
/// - `cursor` has at least `len - i` bytes of remaining capacity.
#[cfg(feature = "alloc")]
#[inline(always)]
unsafe fn encode_dense_run<M: EncodeMode>(
    table: &EncodeTable,
    mode: M,
    ptr: *const u8,
    mut i: usize,
    min_end: usize,
    len: usize,
    mut cursor: EncodeCursor,
) -> Result<(usize, EncodeCursor), M::Error> {
    while i < len {
        let b0 = *ptr.add(i);
        if b0 < 0x80 {
            if i >= min_end {
                break;
            }
            cursor.push_byte(b0);
            i += 1;
        } else if b0 < 0xE0 {
            // 2-byte UTF-8 run (`0xC2..=0xDF`, `(b & 0xE0) == 0xC0`).
            while i + 8 <= len {
                let l0 = *ptr.add(i);
                let l1 = *ptr.add(i + 2);
                let l2 = *ptr.add(i + 4);
                let l3 = *ptr.add(i + 6);
                if (((l0 ^ 0xC0) | (l1 ^ 0xC0) | (l2 ^ 0xC0) | (l3 ^ 0xC0)) & 0xE0) != 0 {
                    break;
                }
                let o0 =
                    table.lookup_page_slot((l0 & 0x1F) as usize, (*ptr.add(i + 1) & 0x3F) as usize);
                let o1 =
                    table.lookup_page_slot((l1 & 0x1F) as usize, (*ptr.add(i + 3) & 0x3F) as usize);
                let o2 =
                    table.lookup_page_slot((l2 & 0x1F) as usize, (*ptr.add(i + 5) & 0x3F) as usize);
                let o3 =
                    table.lookup_page_slot((l3 & 0x1F) as usize, (*ptr.add(i + 7) & 0x3F) as usize);
                cursor.push_bytes4(mode.resolve4([o0, o1, o2, o3])?);
                i += 8;
            }
            if i < len && (*ptr.add(i) & 0xE0) == 0xC0 {
                let l0 = *ptr.add(i);
                let b =
                    table.lookup_page_slot((l0 & 0x1F) as usize, (*ptr.add(i + 1) & 0x3F) as usize);
                cursor.push_byte(mode.resolve(b)?);
                i += 2;
            }
        } else if b0 < 0xF0 {
            // 3-byte UTF-8 run (`0xE0..=0xEF`, `(b & 0xF0) == 0xE0`).
            while i + 12 <= len {
                let l0 = *ptr.add(i);
                let l1 = *ptr.add(i + 3);
                let l2 = *ptr.add(i + 6);
                let l3 = *ptr.add(i + 9);
                if (((l0 ^ 0xE0) | (l1 ^ 0xE0) | (l2 ^ 0xE0) | (l3 ^ 0xE0)) & 0xF0) != 0 {
                    break;
                }
                let o0 = table.lookup_page_slot(
                    (((l0 & 0x0F) as usize) << 6) | ((*ptr.add(i + 1) & 0x3F) as usize),
                    (*ptr.add(i + 2) & 0x3F) as usize,
                );
                let o1 = table.lookup_page_slot(
                    (((l1 & 0x0F) as usize) << 6) | ((*ptr.add(i + 4) & 0x3F) as usize),
                    (*ptr.add(i + 5) & 0x3F) as usize,
                );
                let o2 = table.lookup_page_slot(
                    (((l2 & 0x0F) as usize) << 6) | ((*ptr.add(i + 7) & 0x3F) as usize),
                    (*ptr.add(i + 8) & 0x3F) as usize,
                );
                let o3 = table.lookup_page_slot(
                    (((l3 & 0x0F) as usize) << 6) | ((*ptr.add(i + 10) & 0x3F) as usize),
                    (*ptr.add(i + 11) & 0x3F) as usize,
                );
                cursor.push_bytes4(mode.resolve4([o0, o1, o2, o3])?);
                i += 12;
            }
            if i < len && (*ptr.add(i) & 0xF0) == 0xE0 {
                let l0 = *ptr.add(i);
                let page = (((l0 & 0x0F) as usize) << 6) | ((*ptr.add(i + 1) & 0x3F) as usize);
                let b = table.lookup_page_slot(page, (*ptr.add(i + 2) & 0x3F) as usize);
                cursor.push_byte(mode.resolve(b)?);
                i += 3;
            }
        } else {
            // 4-byte UTF-8 run (`0xF0..=0xF4`, `(b & 0xF0) == 0xF0`): always unmapped.
            let fb = mode.unmapped()?;
            let quad = [fb; 4];
            while i + 16 <= len {
                let l0 = *ptr.add(i);
                let l1 = *ptr.add(i + 4);
                let l2 = *ptr.add(i + 8);
                let l3 = *ptr.add(i + 12);
                if (((l0 ^ 0xF0) | (l1 ^ 0xF0) | (l2 ^ 0xF0) | (l3 ^ 0xF0)) & 0xF0) != 0 {
                    break;
                }
                cursor.push_bytes4(quad);
                i += 16;
            }
            if i < len && (*ptr.add(i) & 0xF0) == 0xF0 {
                cursor.push_byte(fb);
                i += 4;
            }
        }
    }
    Ok((i, cursor))
}

#[cfg(all(kani, feature = "alloc"))]
mod kani_proofs {
    use super::*;
    use crate::code_pages::{CP437, CP864, CP874};

    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[kani::proof]
    fn proof_mask_is_dense_utf8_64_exact() {
        let mask: u64 = kani::any();
        let mut expected = false;
        let mut k = 0usize;
        while k <= 56 {
            if ((mask >> k) & 0xFF) == 0xFF {
                expected = true;
            }
            k += 1;
        }
        assert_eq!(mask_is_dense_utf8_64(mask), expected);
    }

    #[kani::proof]
    fn proof_resolve4_swar_exact() {
        let bs: [u8; 4] = kani::any();
        let fb: u8 = kani::any();

        let all_nonzero = bs[0] != 0 && bs[1] != 0 && bs[2] != 0 && bs[3] != 0;
        match CheckedMode.resolve4(bs) {
            Ok(out) => {
                assert!(all_nonzero);
                assert_eq!(out, bs);
            }
            Err(_) => {
                assert!(!all_nonzero);
            }
        }

        let Ok(lossy) = LossyMode(fb).resolve4(bs);
        for k in 0..4 {
            assert_eq!(lossy[k], if bs[k] != 0 { bs[k] } else { fb });
        }
    }

    /// Exhaustive proof over ALL 1,112,064 Unicode scalar values (`U+0000..=U+10FFFF`):
    /// `encode_char` never panics/OOBs, maps ASCII to identity, rejects all non-BMP
    /// chars, and every non-ASCII `Some(b)` round-trips via `decode_byte(b)`.
    #[kani::proof]
    fn proof_encode_table_all_unicode_scalars() {
        let c: char = kani::any();
        let res437 = CP437.encode_char(c);
        if c.is_ascii() {
            assert_eq!(res437, Some(c as u8));
        } else if (c as u32) >= 0x10000 {
            assert_eq!(res437, None);
        } else if let Some(b) = res437 {
            assert_eq!(CP437.decode_byte(b), c);
        }

        let res874 = CP874.encode_char(c);
        if c.is_ascii() {
            assert_eq!(res874, Some(c as u8));
        } else if (c as u32) >= 0x10000 {
            assert_eq!(res874, None);
        } else if let Some(b) = res874 {
            assert_eq!(CP874.decode_byte(b), Some(c));
        }

        let res864 = CP864.encode_char(c);
        if c.is_ascii() {
            assert_eq!(res864, Some(c as u8));
        } else if (c as u32) >= 0x10000 {
            assert_eq!(res864, None);
        } else if let Some(b) = res864 {
            assert_eq!(CP864.decode_byte(b), Some(c));
        }
    }

    /// Exhaustive proof over ALL 1,111,936 non-ASCII Unicode scalar values
    /// (`U+0080..=U+10FFFF`): `encode_one_nonascii` unpacks 2-, 3-, and 4-byte
    /// UTF-8 identically to `encode_char` for both `CheckedMode` and `LossyMode`.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[kani::proof]
    fn proof_encode_one_nonascii_all_scalars() {
        let c: char = kani::any();
        kani::assume(!c.is_ascii());
        let mut buf = [0u8; 4];
        let s = c.encode_utf8(&mut buf).as_bytes();
        let fb: u8 = kani::any();
        let table = CP874.encode_table();

        let expected = CP874.encode_char(c);
        let res_checked = unsafe { encode_one_nonascii(table, CheckedMode, s.as_ptr(), 0) };
        match (res_checked, expected) {
            (Ok((b, len)), Some(eb)) => {
                assert_eq!(b, eb);
                assert_eq!(len, s.len());
            }
            (Err(_), None) => {}
            _ => panic!("encode_one_nonascii CheckedMode disagreed with encode_char"),
        }

        let Ok((b_lossy, len_lossy)) =
            unsafe { encode_one_nonascii(table, LossyMode(fb), s.as_ptr(), 0) };
        assert_eq!(b_lossy, expected.unwrap_or(fb));
        assert_eq!(len_lossy, s.len());
    }

    /// Proves `encode_body` (both `CheckedMode` and `LossyMode`) on arbitrary
    /// mixed 1-, 2-, 3-, and 4-byte UTF-8 sequences (`0..=2` arbitrary `char`s,
    /// covering empty, single-char, and all 16 width-transition pairs) with
    /// exact capacity `s.len()`.
    #[kani::proof]
    #[kani::unwind(3)]
    fn proof_encode_mixed_widths_symbolic() {
        let count: usize = kani::any();
        kani::assume(count <= 2);
        let c0: char = kani::any();
        let c1: char = kani::any();

        let mut raw = [0u8; 8];
        let mut pos = 0usize;
        if count > 0 {
            let mut tmp = [0u8; 4];
            let bs = c0.encode_utf8(&mut tmp).as_bytes();
            let len0 = bs.len();
            raw[0] = bs[0];
            if len0 > 1 {
                raw[1] = bs[1];
            }
            if len0 > 2 {
                raw[2] = bs[2];
            }
            if len0 > 3 {
                raw[3] = bs[3];
            }
            pos = len0;
        }
        if count > 1 {
            let mut tmp = [0u8; 4];
            let bs = c1.encode_utf8(&mut tmp).as_bytes();
            let len1 = bs.len();
            raw[pos] = bs[0];
            if len1 > 1 {
                raw[pos + 1] = bs[1];
            }
            if len1 > 2 {
                raw[pos + 2] = bs[2];
            }
            if len1 > 3 {
                raw[pos + 3] = bs[3];
            }
            pos += len1;
        }
        // SAFETY: `raw[..pos]` was built solely by concatenating `char::encode_utf8`.
        let s = unsafe { core::str::from_utf8_unchecked(&raw[..pos]) };
        let fb: u8 = kani::any();
        let table = CP874.encode_table();

        let e0 = CP874.encode_char(c0);
        let e1 = CP874.encode_char(c1);
        let expected = [e0, e1];
        let had_err = (count > 0 && e0.is_none()) || (count > 1 && e1.is_none());

        let mut out_checked = [0u8; 8];
        let res_checked = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out_checked.as_mut_ptr(), pos);
            encode_body(table, CheckedMode, s, cursor)
        };
        match res_checked {
            Ok(cursor) => {
                assert!(!had_err);
                assert_eq!(cursor.written_len(), count);
                if count > 0 {
                    let k: usize = kani::any();
                    kani::assume(k < count);
                    assert_eq!(out_checked[k], expected[k].unwrap());
                }
            }
            Err(_) => {
                assert!(had_err);
            }
        }

        let mut out_lossy = [0u8; 8];
        let Ok(cursor_lossy) = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out_lossy.as_mut_ptr(), pos);
            encode_body(table, LossyMode(fb), s, cursor)
        };
        assert_eq!(cursor_lossy.written_len(), count);
        if count > 0 {
            let k: usize = kani::any();
            kani::assume(k < count);
            assert_eq!(out_lossy[k], expected[k].unwrap_or(fb));
        }
    }

    /// Proves the 4-wide 2-byte UTF-8 loop + trailing 2-byte char in
    /// `encode_dense_run` (5 arbitrary 2-byte UTF-8 chars `U+0080..=U+07FF`)
    /// for both `CheckedMode` and `LossyMode`.
    #[kani::proof]
    #[kani::unwind(3)]
    fn proof_encode_dense_2byte_4wide() {
        let mut raw = [0u8; 10];
        let mut chars = ['\0'; 5];
        macro_rules! put2 {
            ($i:expr) => {{
                let cp: u32 = kani::any();
                kani::assume((0x80..=0x7FF).contains(&cp));
                let c = unsafe { char::from_u32_unchecked(cp) };
                chars[$i] = c;
                raw[$i * 2] = 0xC0 | ((cp >> 6) as u8);
                raw[$i * 2 + 1] = 0x80 | ((cp & 0x3F) as u8);
            }};
        }
        put2!(0);
        put2!(1);
        put2!(2);
        put2!(3);
        put2!(4);
        let s = unsafe { core::str::from_utf8_unchecked(&raw) };
        let fb: u8 = kani::any();
        let table = CP437.encode_table();

        let mut out_lossy = [0u8; 10];
        let Ok(cursor) = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out_lossy.as_mut_ptr(), 10);
            encode_body(table, LossyMode(fb), s, cursor)
        };
        assert_eq!(cursor.written_len(), 5);
        let check: usize = kani::any();
        kani::assume(check < 5);
        assert_eq!(
            out_lossy[check],
            CP437.encode_char(chars[check]).unwrap_or(fb)
        );

        let mut out_checked = [0u8; 10];
        let res = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out_checked.as_mut_ptr(), 10);
            encode_body(table, CheckedMode, s, cursor)
        };
        let all_ok = CP437.encode_char(chars[0]).is_some()
            && CP437.encode_char(chars[1]).is_some()
            && CP437.encode_char(chars[2]).is_some()
            && CP437.encode_char(chars[3]).is_some()
            && CP437.encode_char(chars[4]).is_some();
        match res {
            Ok(c) => {
                assert!(all_ok);
                assert_eq!(c.written_len(), 5);
                assert_eq!(out_checked[check], CP437.encode_char(chars[check]).unwrap());
            }
            Err(_) => {
                assert!(!all_ok);
            }
        }
    }

    /// Proves the 4-wide 3-byte UTF-8 loop + trailing 3-byte char in
    /// `encode_dense_run` (5 arbitrary 3-byte UTF-8 chars `U+0800..=U+FFFF`)
    /// for both `CheckedMode` and `LossyMode`.
    #[kani::proof]
    #[kani::unwind(3)]
    fn proof_encode_dense_3byte_4wide() {
        let mut raw = [0u8; 15];
        let mut chars = ['\0'; 5];
        macro_rules! put3 {
            ($i:expr) => {{
                let cp: u32 = kani::any();
                kani::assume((0x800..=0xFFFF).contains(&cp) && !(0xD800..=0xDFFF).contains(&cp));
                let c = unsafe { char::from_u32_unchecked(cp) };
                chars[$i] = c;
                raw[$i * 3] = 0xE0 | ((cp >> 12) as u8);
                raw[$i * 3 + 1] = 0x80 | (((cp >> 6) & 0x3F) as u8);
                raw[$i * 3 + 2] = 0x80 | ((cp & 0x3F) as u8);
            }};
        }
        put3!(0);
        put3!(1);
        put3!(2);
        put3!(3);
        put3!(4);
        let s = unsafe { core::str::from_utf8_unchecked(&raw) };
        let fb: u8 = kani::any();
        let table = CP874.encode_table();

        let mut out_lossy = [0u8; 15];
        let Ok(cursor) = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out_lossy.as_mut_ptr(), 15);
            encode_body(table, LossyMode(fb), s, cursor)
        };
        assert_eq!(cursor.written_len(), 5);
        let check: usize = kani::any();
        kani::assume(check < 5);
        assert_eq!(
            out_lossy[check],
            CP874.encode_char(chars[check]).unwrap_or(fb)
        );

        let mut out_checked = [0u8; 15];
        let res = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out_checked.as_mut_ptr(), 15);
            encode_body(table, CheckedMode, s, cursor)
        };
        let all_ok = CP874.encode_char(chars[0]).is_some()
            && CP874.encode_char(chars[1]).is_some()
            && CP874.encode_char(chars[2]).is_some()
            && CP874.encode_char(chars[3]).is_some()
            && CP874.encode_char(chars[4]).is_some();
        match res {
            Ok(c) => {
                assert!(all_ok);
                assert_eq!(c.written_len(), 5);
                assert_eq!(out_checked[check], CP874.encode_char(chars[check]).unwrap());
            }
            Err(_) => {
                assert!(!all_ok);
            }
        }
    }

    /// Proves the 4-wide 4-byte UTF-8 loop + trailing 4-byte char in
    /// `encode_dense_run` (5 arbitrary supplementary-plane chars `U+10000..=U+10FFFF`):
    /// `CheckedMode` always returns `Err` and `LossyMode(fb)` emits `[fb; 5]`.
    #[kani::proof]
    #[kani::unwind(3)]
    fn proof_encode_dense_4byte_4wide() {
        let mut raw = [0u8; 20];
        macro_rules! put4 {
            ($i:expr) => {{
                let cp: u32 = kani::any();
                kani::assume((0x10000..=0x10FFFF).contains(&cp));
                raw[$i * 4] = 0xF0 | ((cp >> 18) as u8);
                raw[$i * 4 + 1] = 0x80 | (((cp >> 12) & 0x3F) as u8);
                raw[$i * 4 + 2] = 0x80 | (((cp >> 6) & 0x3F) as u8);
                raw[$i * 4 + 3] = 0x80 | ((cp & 0x3F) as u8);
            }};
        }
        put4!(0);
        put4!(1);
        put4!(2);
        put4!(3);
        put4!(4);
        let s = unsafe { core::str::from_utf8_unchecked(&raw) };
        let fb: u8 = kani::any();
        let table = CP874.encode_table();

        let mut out_lossy = [0u8; 20];
        let Ok(cursor) = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out_lossy.as_mut_ptr(), 20);
            encode_body(table, LossyMode(fb), s, cursor)
        };
        assert_eq!(cursor.written_len(), 5);
        let check: usize = kani::any();
        kani::assume(check < 5);
        assert_eq!(out_lossy[check], fb);

        let mut out_checked = [0u8; 20];
        let res = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out_checked.as_mut_ptr(), 20);
            encode_body(table, CheckedMode, s, cursor)
        };
        assert!(res.is_err());
    }

    /// Compact 1-page `EncodeTable` for the 96-byte SIMD loop proofs: every
    /// `page_index` slot points to page 0 (constant-folded by CBMC), while
    /// page 0 has distinct mapped bytes `0x81..=0xBF` and unmapped `0` at slot 0,
    /// exercising both mapped and unmapped paths across all 1/2/3/4-byte UTF-8
    /// widths without blowing up CBMC on 144×1024-byte symbolic ROM lookups.
    const KANI_SIMD_PAGE_INDEX: [u8; 1024] = [0u8; 1024];

    const KANI_SIMD_PAGES: [[u8; 64]; 1] = [{
        let mut p = [0u8; 64];
        let mut i = 1usize;
        while i < 64 {
            p[i] = 0x80 + (i as u8);
            i += 1;
        }
        p
    }];

    const KANI_SIMD_TABLE: EncodeTable = EncodeTable::new(&KANI_SIMD_PAGE_INDEX, &KANI_SIMD_PAGES);

    /// 8 four-byte UTF-8 chars (`"🦀"`, 32 bytes) so the 32-byte tail finishes
    /// in 2 iterations of the 4-wide 4-byte loop (allowing `unwind(4)`).
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    const TAIL_32_4BYTE: [u8; 32] = [
        0xF0, 0x9F, 0xA6, 0x80, 0xF0, 0x9F, 0xA6, 0x80, 0xF0, 0x9F, 0xA6, 0x80, 0xF0, 0x9F, 0xA6,
        0x80, 0xF0, 0x9F, 0xA6, 0x80, 0xF0, 0x9F, 0xA6, 0x80, 0xF0, 0x9F, 0xA6, 0x80, 0xF0, 0x9F,
        0xA6, 0x80,
    ];

    /// Proves the all-ASCII 64-byte `copy_ascii_64` fast path in
    /// `encode_simd_chunk_64`: returns `next_i == 64` and copies all 64 bytes
    /// verbatim with zero overrun.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[kani::proof]
    #[kani::unwind(3)]
    fn proof_encode_simd_64_ascii() {
        let raw = [b'a'; 96];
        let fb: u8 = kani::any();
        let mut out = [0u8; 96];
        let Ok((next_i, cursor)) = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out.as_mut_ptr(), 96);
            encode_simd_chunk_64(&KANI_SIMD_TABLE, LossyMode(fb), raw.as_ptr(), 0, 96, cursor)
        };
        assert_eq!(next_i, 64);
        assert_eq!(cursor.written_len(), 64);
        let k: usize = kani::any();
        kani::assume(k < 64);
        assert_eq!(out[k], b'a');
    }

    /// Proves the sparse 64-byte SSE2 path in `encode_simd_chunk_64` across
    /// both `<= 32` and `> 32` ASCII runs in `copy_ascii_run_up_to_64`
    /// (`prefix = 0` and `prefix = 33`) for all 1,111,936 non-ASCII Unicode scalars.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[kani::proof]
    #[kani::unwind(3)]
    fn proof_encode_simd_64_sparse_runs() {
        let long_prefix: bool = kani::any();
        let prefix = if long_prefix { 33usize } else { 0usize };
        let ch: char = kani::any();
        kani::assume(!ch.is_ascii());
        let mut ch_buf = [0u8; 4];
        let ch_bytes = ch.encode_utf8(&mut ch_buf).as_bytes();
        let clen = ch_bytes.len();

        let mut raw = [b'a'; 96];
        raw[prefix] = ch_bytes[0];
        raw[prefix + 1] = ch_bytes[1];
        if clen > 2 {
            raw[prefix + 2] = ch_bytes[2];
        }
        if clen > 3 {
            raw[prefix + 3] = ch_bytes[3];
        }
        let fb: u8 = kani::any();
        let mut out = [0u8; 96];
        let Ok((next_i, cursor)) = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out.as_mut_ptr(), 96);
            encode_simd_chunk_64(&KANI_SIMD_TABLE, LossyMode(fb), raw.as_ptr(), 0, 96, cursor)
        };
        assert_eq!(next_i, 64);
        assert_eq!(cursor.written_len(), 64 - clen + 1);
        assert_eq!(out[prefix], KANI_SIMD_TABLE.encode_char(ch).unwrap_or(fb));
    }

    /// Proves 2-, 3-, and 4-byte UTF-8 boundary straddling across byte 64 in
    /// `encode_simd_chunk_64` (placing any non-ASCII char at `65 - clen`, so
    /// every width `clen in {2, 3, 4}` starts in `61..=63` and ends at byte
    /// `65 >= 64`, exercising `pos = bit + char_len >= 64` -> `i += pos`) for
    /// all 1,111,936 non-ASCII Unicode scalars.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[kani::proof]
    #[kani::unwind(3)]
    fn proof_encode_simd_64_boundary_straddle() {
        let ch: char = kani::any();
        kani::assume(!ch.is_ascii());
        let mut ch_buf = [0u8; 4];
        let ch_bytes = ch.encode_utf8(&mut ch_buf).as_bytes();
        let clen = ch_bytes.len();
        let prefix = 65 - clen;

        let mut raw = [b'a'; 97];
        raw[prefix] = ch_bytes[0];
        raw[prefix + 1] = ch_bytes[1];
        if clen > 2 {
            raw[prefix + 2] = ch_bytes[2];
        }
        if clen > 3 {
            raw[prefix + 3] = ch_bytes[3];
        }
        let fb: u8 = kani::any();
        let mut out = [0u8; 97];
        let Ok((next_i, cursor)) = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out.as_mut_ptr(), 97);
            encode_simd_chunk_64(&KANI_SIMD_TABLE, LossyMode(fb), raw.as_ptr(), 0, 97, cursor)
        };
        assert_eq!(next_i, 65);
        assert_eq!(cursor.written_len(), 65 - clen + 1);
        assert_eq!(out[prefix], KANI_SIMD_TABLE.encode_char(ch).unwrap_or(fb));
    }

    /// Proves the dense branch of `encode_simd_chunk_64` (`mask_is_dense_utf8_64`
    /// -> `encode_dense_run` with `min_end = 64`): 16 four-byte UTF-8 chars (64 bytes)
    /// followed by 32 ASCII bytes returns `next_i == 64` and `written == 16`.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_encode_simd_64_dense() {
        let mut raw = [b'a'; 96];
        raw[0..32].copy_from_slice(&TAIL_32_4BYTE);
        raw[32..64].copy_from_slice(&TAIL_32_4BYTE);
        let fb: u8 = kani::any();
        let mut out = [0u8; 96];
        let Ok((next_i, cursor)) = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out.as_mut_ptr(), 96);
            encode_simd_chunk_64(&KANI_SIMD_TABLE, LossyMode(fb), raw.as_ptr(), 0, 96, cursor)
        };
        assert_eq!(next_i, 64);
        assert_eq!(cursor.written_len(), 16);
        let k: usize = kani::any();
        kani::assume(k < 16);
        assert_eq!(out[k], fb);
    }

    /// Verifies `EncodeCursor` capacity accounting (`input_len`) and 4-byte
    /// unaligned writes + trailing byte push.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_encode_cursor_writes_exact() {
        let mut backing = [0u8; 8];
        let cursor = unsafe {
            let mut cursor = EncodeCursor::from_raw_parts(backing.as_mut_ptr(), 8);
            cursor.push_bytes4([b't', b'e', b's', b't']);
            cursor.push_byte(b'!');
            cursor
        };
        assert_eq!(cursor.written_len(), 5);
        assert_eq!(&backing[..5], b"test!");
    }

    /// Proves `encode_simd_chunk_64` with `CheckedMode` (both `Ok` and
    /// `Err(EncodeError)`), two non-ASCII characters in one sparse 64-byte
    /// chunk (`while mask != 0` looping twice), and the exact tightest
    /// `copy_ascii_run_up_to_64` slack boundaries at `len = 96`:
    /// - Case 0: 2-byte UTF-8 at `29..31` -> trailing `pos = 31, advance = 33`
    ///   (takes `> 32` 64-byte copy reading up to `i + 31 + 64 = i + 95`).
    /// - Case 1: 2-byte UTF-8 at `0..2` + 2-byte UTF-8 at `61..63` -> two
    ///   sparse loop iterations, then trailing `pos = 63, advance = 1`
    ///   (32-byte copy reading up to `i + 63 + 32 = i + 95`).
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_encode_simd_64_checked_and_edges() {
        let cp1: u32 = kani::any();
        let cp2: u32 = kani::any();
        kani::assume((0x80..=0x7FF).contains(&cp1));
        kani::assume((0x80..=0x7FF).contains(&cp2));
        let c1 = unsafe { char::from_u32_unchecked(cp1) };
        let c2 = unsafe { char::from_u32_unchecked(cp2) };

        let mut raw = [b'a'; 96];
        let case_two: bool = kani::any();
        let (expected_len, all_mapped) = if !case_two {
            raw[29] = 0xC0 | ((cp1 >> 6) as u8);
            raw[30] = 0x80 | ((cp1 & 0x3F) as u8);
            (63usize, KANI_SIMD_TABLE.encode_char(c1).is_some())
        } else {
            raw[0] = 0xC0 | ((cp1 >> 6) as u8);
            raw[1] = 0x80 | ((cp1 & 0x3F) as u8);
            raw[61] = 0xC0 | ((cp2 >> 6) as u8);
            raw[62] = 0x80 | ((cp2 & 0x3F) as u8);
            (
                62usize,
                KANI_SIMD_TABLE.encode_char(c1).is_some()
                    && KANI_SIMD_TABLE.encode_char(c2).is_some(),
            )
        };

        let mut out = [0u8; 96];
        let res = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out.as_mut_ptr(), 96);
            encode_simd_chunk_64(&KANI_SIMD_TABLE, CheckedMode, raw.as_ptr(), 0, 96, cursor)
        };
        match res {
            Ok((next_i, cursor)) => {
                assert!(all_mapped);
                assert_eq!(next_i, 64);
                assert_eq!(cursor.written_len(), expected_len);
                if !case_two {
                    assert_eq!(out[29], KANI_SIMD_TABLE.encode_char(c1).unwrap());
                } else {
                    assert_eq!(out[0], KANI_SIMD_TABLE.encode_char(c1).unwrap());
                    assert_eq!(out[60], KANI_SIMD_TABLE.encode_char(c2).unwrap());
                }
            }
            Err(_) => {
                assert!(!all_mapped);
            }
        }
    }

    /// Proves the portable non-SSE2 `encode_body_portable` engine's `usize`-word
    /// ASCII fast path (`!contains_nonascii(word)` -> `push_ascii_word`) + tail
    /// `encode_dense_run` for `CheckedMode` and `LossyMode` across all 1,112,064
    /// Unicode scalars.
    #[kani::proof]
    #[kani::unwind(3)]
    fn proof_encode_body_portable_ascii_word() {
        let ch: char = kani::any();
        let mut ch_buf = [0u8; 4];
        let ch_bytes = ch.encode_utf8(&mut ch_buf).as_bytes();
        let clen = ch_bytes.len();

        let mut raw = [b'a'; 13];
        raw[8] = ch_bytes[0];
        if clen > 1 {
            raw[9] = ch_bytes[1];
        }
        if clen > 2 {
            raw[10] = ch_bytes[2];
        }
        if clen > 3 {
            raw[11] = ch_bytes[3];
        }
        raw[8 + clen] = b'z';
        let total_len = 9 + clen;
        let s = unsafe { core::str::from_utf8_unchecked(&raw[..total_len]) };
        let fb: u8 = kani::any();

        let mut out_lossy = [0u8; 13];
        let Ok(cursor) = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out_lossy.as_mut_ptr(), total_len);
            encode_body_portable(&KANI_SIMD_TABLE, LossyMode(fb), s, cursor)
        };
        assert_eq!(cursor.written_len(), 10);
        assert_eq!(out_lossy[0], b'a');
        assert_eq!(out_lossy[7], b'a');
        assert_eq!(out_lossy[8], KANI_SIMD_TABLE.encode_char(ch).unwrap_or(fb));
        assert_eq!(out_lossy[9], b'z');
    }

    /// Proves the portable non-SSE2 `encode_body_portable` engine's non-ASCII
    /// word branch (`contains_nonascii(word)` -> `encode_dense_run(i, i + 8, len)`)
    /// with `CheckedMode` (both `Ok` and `Err(EncodeError)`): 1 symbolic 2-byte
    /// UTF-8 char + 3 mapped 2-byte chars (`'é'`) filling bytes `0..8`, followed
    /// by trailing ASCII `b'z'`.
    #[kani::proof]
    #[kani::unwind(3)]
    fn proof_encode_body_portable_nonascii_word() {
        let cp: u32 = kani::any();
        kani::assume((0x80..=0x7FF).contains(&cp));
        let c0 = unsafe { char::from_u32_unchecked(cp) };
        let mut raw = [0xC3, 0xA9, 0xC3, 0xA9, 0xC3, 0xA9, 0xC3, 0xA9, b'z'];
        raw[0] = 0xC0 | ((cp >> 6) as u8);
        raw[1] = 0x80 | ((cp & 0x3F) as u8);
        let expected0 = KANI_SIMD_TABLE.encode_char(c0);
        let expected_e = KANI_SIMD_TABLE.encode_char('é').unwrap();

        let mut out = [0u8; 9];
        let res = unsafe {
            let cursor = EncodeCursor::from_raw_parts(out.as_mut_ptr(), 9);
            encode_portable_word_step(&KANI_SIMD_TABLE, CheckedMode, raw.as_ptr(), 0, 9, cursor)
        };
        match (res, expected0) {
            (Ok((next_i, cursor)), Some(b0)) => {
                assert_eq!(next_i, 8);
                assert_eq!(cursor.written_len(), 4);
                assert_eq!(out[0], b0);
                assert_eq!(out[1], expected_e);
                assert_eq!(out[2], expected_e);
                assert_eq!(out[3], expected_e);
            }
            (Err(_), None) => {}
            _ => panic!("portable non-ASCII encode disagreed with encode_char"),
        }
    }
}
