pub(crate) mod complete;
pub(crate) mod incomplete;

#[cfg(feature = "alloc")]
use alloc::string::String;
#[cfg(feature = "alloc")]
use alloc::vec::Vec;
#[cfg(feature = "alloc")]
use core::mem::MaybeUninit;
use core::num::NonZeroU32;

/// A decode-table entry: the UTF-8 bytes of one codepoint packed as the
/// little-endian [`NonZeroU32`] `[buf0, buf1, buf2, len]`.
///
/// `len` occupies the high byte and is always `1..=3`, so the value is never
/// zero. That lets `Option<Entry>` use `0` as its `None` niche (undefined byte),
/// keeping an incomplete table's entries four bytes with a single-load read.
#[derive(Copy, Clone)]
#[repr(transparent)]
pub(crate) struct Entry(NonZeroU32);

impl Entry {
    /// Build an entry from up to three UTF-8 bytes and their length (`1..=3`).
    pub const fn new(buf: [u8; 3], len: u8) -> Entry {
        match NonZeroU32::new(u32::from_le_bytes([buf[0], buf[1], buf[2], len])) {
            Some(packed) => Entry(packed),
            // `len == 0` would collide with the `Option<Entry>` niche (`None`).
            None => panic!("entry len must be 1..=3"),
        }
    }

    /// Build an entry from a `char` (incomplete decoder fallback).
    ///
    /// Panics if `c` needs 4 bytes in UTF-8 (entries hold at most 3).
    #[cfg(feature = "alloc")]
    pub fn from_char(c: char) -> Self {
        let len = c.len_utf8();
        assert!(len < 4);
        let mut buf = [0; 3];
        c.encode_utf8(&mut buf);
        Entry::new(buf, len as u8)
    }

    /// UTF-8 byte length (`1..=3`). Only needed by the bulk decoder's advance.
    #[cfg(feature = "alloc")]
    #[inline]
    pub const fn len(self) -> usize {
        (self.0.get() >> 24) as usize
    }

    #[inline]
    pub const fn to_char(self) -> char {
        let [b0, b1, b2, len] = self.0.get().to_le_bytes();
        let cp = match len {
            1 => b0 as u32,
            2 => ((b0 as u32 & 0x1F) << 6) | (b1 as u32 & 0x3F),
            _ => ((b0 as u32 & 0x0F) << 12) | ((b1 as u32 & 0x3F) << 6) | (b2 as u32 & 0x3F),
        };
        // SAFETY: table contents are valid UTF-8 for exactly one scalar value.
        unsafe { char::from_u32_unchecked(cp) }
    }

    /// The entry packed as `[b0, b1, b2, len]` — little-endian on every target,
    /// so the UTF-8 bytes land in sequence. Only the first [`len`](Self::len)
    /// bytes are meaningful; the trailing `len` byte is overshoot to overwrite.
    #[cfg(feature = "alloc")]
    #[inline]
    pub const fn utf8_word(self) -> [u8; 4] {
        self.0.get().to_le_bytes()
    }
}

/// Zero-cost table lookup abstraction unifying complete, checked-incomplete,
/// and fallback-incomplete bulk decoding behind a single shared engine.
#[cfg(feature = "alloc")]
pub(crate) trait DecodeTable: Copy {
    type Error;

    fn lookup(self, b: u8, pos: usize) -> Result<Entry, Self::Error>;
}

#[cfg(all(
    feature = "alloc",
    not(all(target_arch = "x86_64", target_feature = "sse2"))
))]
const USIZE_SIZE: usize = core::mem::size_of::<usize>();

/// Inputs up to this length are decoded into a stack buffer first so we perform
/// a single exact-sized heap allocation (zero `realloc`, zero over-allocation,
/// and zero heap traffic on `DecodeError`). Kept small on 32-bit/embedded
/// targets.
#[cfg(all(feature = "alloc", target_pointer_width = "64"))]
const STACK_INPUT_LIMIT: usize = 512;
#[cfg(all(feature = "alloc", not(target_pointer_width = "64")))]
const STACK_INPUT_LIMIT: usize = 64;

#[cfg(feature = "alloc")]
const STACK_BUF_SIZE: usize = STACK_INPUT_LIMIT * 3 + 1;

/// 16-byte-aligned scratch buffer (matching the System V x86-64 stack ABI so
/// no dynamic stack realignment is needed) to keep the trailing stack-to-heap
/// `memcpy` aligned for vector loads after narrow 4-byte writes.
#[cfg(feature = "alloc")]
#[repr(C, align(16))]
pub(crate) struct AlignedStackBuf<const N: usize>(pub(crate) [MaybeUninit<u8>; N]);

/// A write cursor over a caller-owned byte buffer (either stack scratch space
/// or a [`Vec<u8>`]'s spare capacity).
///
/// Passed by value through the hot decode routines so the write pointer `dst`
/// stays in a register (even across `Result` early returns). Concentrates all
/// bulk-decode buffer `unsafe` behind slack-checked primitives; debug builds
/// assert the slack on every write so Miri and the fuzzers verify every site.
#[cfg(feature = "alloc")]
pub(crate) struct Utf8Cursor {
    base: *mut u8,
    dst: *mut u8,
    end: *mut u8,
}

#[cfg(feature = "alloc")]
impl Utf8Cursor {
    /// Create a cursor covering `cap` writable bytes starting at `base`.
    ///
    /// # Safety
    /// `base..base.add(cap)` must be a single valid writable allocation.
    #[inline(always)]
    unsafe fn from_raw_parts(base: *mut u8, cap: usize) -> Self {
        Self {
            base,
            dst: base,
            end: base.add(cap),
        }
    }

    /// Bytes of reserved capacity still available at the cursor.
    #[inline(always)]
    fn remaining(&self) -> usize {
        self.end as usize - self.dst as usize
    }

    /// Number of UTF-8 bytes written so far.
    #[inline(always)]
    fn written_len(&self) -> usize {
        // SAFETY: `dst` stays within `base..=end` of a single allocation.
        unsafe { self.dst.offset_from(self.base) as usize }
    }

    /// Append one decoded codepoint with a fixed 4-byte unaligned store.
    ///
    /// # Safety
    /// At least 4 bytes of capacity must remain at the cursor.
    #[inline(always)]
    pub unsafe fn push_entry(&mut self, entry: Entry) {
        debug_assert!(self.remaining() >= 4, "push_entry overran buffer");
        self.dst
            .cast::<[u8; 4]>()
            .write_unaligned(entry.utf8_word());
        self.dst = self.dst.add(entry.len());
    }

    /// Append a whole `usize` word of ASCII bytes verbatim.
    ///
    /// # Safety
    /// At least `size_of::<usize>()` bytes of capacity must remain at the cursor.
    #[cfg(not(all(target_arch = "x86_64", target_feature = "sse2")))]
    #[inline(always)]
    pub unsafe fn push_ascii_word(&mut self, word: usize) {
        debug_assert!(
            self.remaining() >= USIZE_SIZE,
            "push_ascii_word overran buffer"
        );
        self.dst
            .cast::<[u8; USIZE_SIZE]>()
            .write_unaligned(word.to_ne_bytes());
        self.dst = self.dst.add(USIZE_SIZE);
    }

    /// Copy 64 bytes from `src` into the buffer and advance by 64.
    ///
    /// # Safety
    /// - `src` must be valid for a 64-byte unaligned read of ASCII bytes.
    /// - At least 64 bytes of capacity must remain at the cursor.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[inline(always)]
    pub unsafe fn copy_ascii_64(&mut self, src: *const u8) {
        debug_assert!(self.remaining() >= 64, "copy_ascii_64 overran buffer");
        core::ptr::copy_nonoverlapping(src, self.dst, 64);
        self.dst = self.dst.add(64);
    }

    /// Copy an ASCII run of `advance` bytes (`<= 64`) from `src` using one
    /// 32-byte overlapping copy on the common `<= 32` path, and two when
    /// `advance > 32`.
    ///
    /// # Safety
    /// - If `advance <= 32`: `src` must be valid for a 32-byte read and cursor
    ///   must have `>= 32` bytes remaining.
    /// - If `advance > 32`: `src` must be valid for a 64-byte read (`advance <= 64`)
    ///   and cursor must have `>= 64` bytes remaining.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[inline(always)]
    pub unsafe fn copy_ascii_run_up_to_64(&mut self, src: *const u8, advance: usize) {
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

/// Allocate output storage for decoding `input_len` bytes, invoke `fill` ONCE
/// with a by-value [`Utf8Cursor`] of capacity `input_len * 3 + 1`, and return
/// the resulting [`String`].
///
/// Each byte yields at most 3 UTF-8 bytes and the final [`Utf8Cursor::push_entry`]
/// may overshoot by a full 4-byte word, so `input_len * 3 + 1` always leaves at
/// least 4 bytes of slack before the last entry.
///
/// Small inputs (`<= STACK_INPUT_LIMIT`) decode into a stack buffer first so
/// only a single exact-sized allocation is made (no `realloc`, and no heap
/// allocation at all if `fill` returns `Err`).
///
/// # Safety
/// `fill` must write only valid UTF-8 bytes into the cursor.
#[cfg(feature = "alloc")]
#[inline(always)]
pub(crate) unsafe fn decode_into_string<E>(
    input_len: usize,
    fill: impl FnOnce(Utf8Cursor) -> Result<Utf8Cursor, E>,
) -> Result<String, E> {
    let cap = input_len * 3 + 1;
    let mut stack = AlignedStackBuf([MaybeUninit::<u8>::uninit(); STACK_BUF_SIZE]);
    let mut heap: Vec<u8> = Vec::new();
    let use_stack = input_len <= STACK_INPUT_LIMIT;
    let base = if use_stack {
        stack.0.as_mut_ptr().cast::<u8>()
    } else {
        heap.reserve_exact(cap);
        heap.as_mut_ptr()
    };
    let cursor = Utf8Cursor::from_raw_parts(base, cap);
    let cursor = fill(cursor)?;
    let len = cursor.written_len();
    if use_stack {
        let mut out = Vec::with_capacity(len);
        core::ptr::copy_nonoverlapping(base, out.as_mut_ptr(), len);
        out.set_len(len);
        Ok(String::from_utf8_unchecked(out))
    } else {
        heap.set_len(len);
        heap.shrink_to_fit();
        Ok(String::from_utf8_unchecked(heap))
    }
}

/// Decode a non-empty slice containing at least one non-ASCII byte, using a
/// 64-byte SSE2 sparse bitmask + 8-byte-unrolled dense loop on `x86_64`.
///
/// # Safety
/// `cursor` must have at least `src.len() * 3 + 1` bytes of capacity remaining.
#[cfg(all(feature = "alloc", target_arch = "x86_64", target_feature = "sse2"))]
#[inline(always)]
pub(crate) unsafe fn decode_body<T: DecodeTable>(
    table: T,
    src: &[u8],
    mut cursor: Utf8Cursor,
) -> Result<Utf8Cursor, T::Error> {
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
                let entry = table.lookup(*ptr.add(i + bit), i + bit)?;
                cursor.copy_ascii_run_up_to_64(ptr.add(i + pos), bit - pos);
                cursor.push_entry(entry);
                pos = bit + 1;
                mask &= mask - 1;
            }
            cursor.copy_ascii_run_up_to_64(ptr.add(i + pos), 64 - pos);
        } else {
            cursor = decode_dense_bytes(table, ptr.add(i), i, 64, cursor)?;
        }
        i += 64;
    }

    decode_dense_bytes(table, ptr.add(i), i, len - i, cursor)
}

/// Portable word-at-a-time ASCII fast path for targets without `x86_64` SSE2.
///
/// # Safety
/// `cursor` must have at least `src.len() * 3 + 1` bytes of capacity remaining.
#[cfg(all(
    feature = "alloc",
    not(all(target_arch = "x86_64", target_feature = "sse2"))
))]
#[inline(always)]
pub(crate) unsafe fn decode_body<T: DecodeTable>(
    table: T,
    src: &[u8],
    mut cursor: Utf8Cursor,
) -> Result<Utf8Cursor, T::Error> {
    let ptr = src.as_ptr();
    let mut i = 0usize;
    let mut iter = src.chunks_exact(USIZE_SIZE);
    for chunk in &mut iter {
        let chunk: &[u8; USIZE_SIZE] = chunk.try_into().unwrap();
        let word = usize::from_ne_bytes(*chunk);
        if contains_nonascii(word) {
            for (j, &b) in chunk.iter().enumerate() {
                cursor.push_entry(table.lookup(b, i + j)?);
            }
        } else {
            cursor.push_ascii_word(word);
        }
        i += USIZE_SIZE;
    }
    decode_dense_bytes(table, ptr.add(i), i, src.len() - i, cursor)
}

/// Tight 8-byte-unrolled dense decoder over `count` bytes starting at `src`
/// (at input offset `base_pos`). Passing `count` directly lets the 64-byte
/// loop eliminate the scalar remainder check as dead code.
///
/// # Safety
/// - `src` must be valid for `count` readable bytes.
/// - `cursor` must have at least `count * 3 + 1` bytes of capacity remaining.
#[cfg(feature = "alloc")]
#[inline(always)]
pub(crate) unsafe fn decode_dense_bytes<T: DecodeTable>(
    table: T,
    src: *const u8,
    base_pos: usize,
    count: usize,
    mut cursor: Utf8Cursor,
) -> Result<Utf8Cursor, T::Error> {
    let mut k = 0usize;
    while k + 8 <= count {
        cursor.push_entry(table.lookup(*src.add(k), base_pos + k)?);
        cursor.push_entry(table.lookup(*src.add(k + 1), base_pos + k + 1)?);
        cursor.push_entry(table.lookup(*src.add(k + 2), base_pos + k + 2)?);
        cursor.push_entry(table.lookup(*src.add(k + 3), base_pos + k + 3)?);
        cursor.push_entry(table.lookup(*src.add(k + 4), base_pos + k + 4)?);
        cursor.push_entry(table.lookup(*src.add(k + 5), base_pos + k + 5)?);
        cursor.push_entry(table.lookup(*src.add(k + 6), base_pos + k + 6)?);
        cursor.push_entry(table.lookup(*src.add(k + 7), base_pos + k + 7)?);
        k += 8;
    }
    while k < count {
        cursor.push_entry(table.lookup(*src.add(k), base_pos + k)?);
        k += 1;
    }
    Ok(cursor)
}

/// 64-bit bitmask of non-ASCII bytes in the 64 bytes at `ptr` (bit `k` set iff
/// `*ptr.add(k) >= 0x80`).
#[cfg(all(feature = "alloc", target_arch = "x86_64", target_feature = "sse2"))]
#[inline(always)]
pub(crate) unsafe fn nonascii_mask_64(ptr: *const u8) -> u64 {
    use core::arch::x86_64::{__m128i, _mm_loadu_si128, _mm_movemask_epi8};
    let v0 = _mm_loadu_si128(ptr as *const __m128i);
    let v1 = _mm_loadu_si128(ptr.add(16) as *const __m128i);
    let v2 = _mm_loadu_si128(ptr.add(32) as *const __m128i);
    let v3 = _mm_loadu_si128(ptr.add(48) as *const __m128i);
    let m0 = _mm_movemask_epi8(v0) as u64;
    let m1 = _mm_movemask_epi8(v1) as u64;
    let m2 = _mm_movemask_epi8(v2) as u64;
    let m3 = _mm_movemask_epi8(v3) as u64;
    m0 | (m1 << 16) | (m2 << 32) | (m3 << 48)
}

/// Cheap 4-instruction density heuristic for a 64-byte mask: true when there
/// are 4 consecutive non-ASCII bytes (99.4% false on 10% non-ASCII, 98% true
/// on 50% non-ASCII, 100% true on extended/all-bad).
#[cfg(all(feature = "alloc", target_arch = "x86_64", target_feature = "sse2"))]
#[inline(always)]
const fn mask_is_dense_64(mask: u64) -> bool {
    let pairs = mask & (mask >> 1);
    (pairs & (pairs >> 2)) != 0
}

//lifted from std internal
#[cfg(all(
    feature = "alloc",
    not(all(target_arch = "x86_64", target_feature = "sse2"))
))]
#[inline]
pub(crate) fn contains_nonascii(v: usize) -> bool {
    const NONASCII_MASK: usize = 0x8080_8080_8080_8080_u64 as usize;
    (NONASCII_MASK & v) != 0
}
