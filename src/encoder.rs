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
    not(all(target_arch = "x86_64", target_feature = "sse2"))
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

    #[cfg(not(all(target_arch = "x86_64", target_feature = "sse2")))]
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

#[cfg(all(feature = "alloc", target_arch = "x86_64", target_feature = "sse2"))]
#[inline(always)]
unsafe fn encode_body<M: EncodeMode>(
    table: &EncodeTable,
    mode: M,
    s: &str,
    mut cursor: EncodeCursor,
) -> Result<EncodeCursor, M::Error> {
    use crate::decoder::nonascii_mask_64;

    let bytes = s.as_bytes();
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0usize;

    // Main 64-byte loop: requires 96 bytes remaining so every 32-byte (and rare
    // 64-byte) overlapping ASCII copy from `ptr.add(i + pos)` stays strictly
    // within `bytes` and `cursor` (since written <= consumed, remaining >= len - (i + pos)).
    while i + 96 <= len {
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
    mut cursor: EncodeCursor,
) -> Result<EncodeCursor, M::Error> {
    use crate::decoder::contains_nonascii;

    let bytes = s.as_bytes();
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0usize;

    while i + USIZE_SIZE <= len {
        let word = ptr.add(i).cast::<[u8; USIZE_SIZE]>().read_unaligned();
        let word = usize::from_ne_bytes(word);
        if !contains_nonascii(word) {
            cursor.push_ascii_word(word);
            i += USIZE_SIZE;
        } else {
            let min_end = i + USIZE_SIZE;
            (i, cursor) = encode_dense_run(table, mode, ptr, i, min_end, len, cursor)?;
        }
    }

    let (_, cursor) = encode_dense_run(table, mode, ptr, i, len, len, cursor)?;
    Ok(cursor)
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
