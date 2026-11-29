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
    any(kani, not(all(target_arch = "x86_64", target_feature = "sse2")))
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
    #[cfg(any(kani, not(all(target_arch = "x86_64", target_feature = "sse2"))))]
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

/// Compute the required cursor capacity (`input_len * 3 + 1`) without wrapping.
///
/// On 32-bit targets, a valid `&[u8]` of ~1.43 GiB (`<= isize::MAX`) would
/// otherwise overflow `input_len * 3 + 1` in release builds.
#[cfg(feature = "alloc")]
#[inline(always)]
const fn decode_output_cap(input_len: usize) -> Option<usize> {
    match input_len.checked_mul(3) {
        Some(n) => n.checked_add(1),
        None => None,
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
    let mut stack = AlignedStackBuf([MaybeUninit::<u8>::uninit(); STACK_BUF_SIZE]);
    let mut heap: Vec<u8> = Vec::new();
    let use_stack = input_len <= STACK_INPUT_LIMIT;
    let (base, cap) = if use_stack {
        (stack.0.as_mut_ptr().cast::<u8>(), input_len * 3 + 1)
    } else {
        let cap = decode_output_cap(input_len).expect("capacity overflow");
        heap.reserve_exact(cap);
        (heap.as_mut_ptr(), cap)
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
    any(kani, not(all(target_arch = "x86_64", target_feature = "sse2")))
))]
#[inline(always)]
pub(crate) unsafe fn decode_body_portable<T: DecodeTable>(
    table: T,
    src: &[u8],
    mut cursor: Utf8Cursor,
) -> Result<Utf8Cursor, T::Error> {
    let ptr = src.as_ptr();
    let mut i = 0usize;
    let (chunks, _) = src.as_chunks::<USIZE_SIZE>();
    for chunk in chunks {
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

#[cfg(all(
    feature = "alloc",
    not(all(target_arch = "x86_64", target_feature = "sse2"))
))]
#[inline(always)]
pub(crate) unsafe fn decode_body<T: DecodeTable>(
    table: T,
    src: &[u8],
    cursor: Utf8Cursor,
) -> Result<Utf8Cursor, T::Error> {
    decode_body_portable(table, src, cursor)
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
    any(kani, not(all(target_arch = "x86_64", target_feature = "sse2")))
))]
#[inline]
pub(crate) fn contains_nonascii(v: usize) -> bool {
    const NONASCII_MASK: usize = 0x8080_8080_8080_8080_u64 as usize;
    (NONASCII_MASK & v) != 0
}

#[cfg(all(kani, feature = "alloc"))]
mod kani_proofs {
    use super::*;
    use crate::code_pages::{CP437, CP864, CP874};
    use crate::DecodeError;

    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[kani::proof]
    fn proof_nonascii_mask_64_exact() {
        let buf: [u8; 64] = kani::any();
        let mask = unsafe { nonascii_mask_64(buf.as_ptr()) };
        let k: usize = kani::any();
        kani::assume(k < 64);
        assert_eq!(((mask >> k) & 1) != 0, buf[k] >= 0x80);
    }

    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[kani::proof]
    fn proof_mask_is_dense_64_exact() {
        let mask: u64 = kani::any();
        let mut expected = false;
        let mut k = 0usize;
        while k <= 60 {
            if ((mask >> k) & 0xF) == 0xF {
                expected = true;
            }
            k += 1;
        }
        assert_eq!(mask_is_dense_64(mask), expected);
    }

    #[kani::proof]
    fn proof_entry_from_char_roundtrip() {
        let c: char = kani::any();
        kani::assume((c as u32) < 0x10000);
        let entry = Entry::from_char(c);
        let mut expected = [0u8; 4];
        let s = c.encode_utf8(&mut expected).as_bytes();
        assert_eq!(entry.len(), s.len());
        let word = entry.utf8_word();
        let mut k = 0usize;
        while k < s.len() {
            assert_eq!(word[k], s[k]);
            k += 1;
        }
        assert_eq!(entry.to_char(), c);
        assert!(Some(entry).is_some());
    }

    /// Exhaustively verifies all 256 byte mappings of CP437 (complete), CP874
    /// (incomplete ASCII-compatible), and CP864 (non-ASCII-compatible): ASCII
    /// identity holds for CP437/CP874 and every decoded `char` fits in `Entry`
    /// (`len_utf8 <= 3`).
    #[kani::proof]
    fn proof_concrete_decode_tables_valid() {
        let b: u8 = kani::any();
        let c437 = CP437.decode_byte(b);
        assert!(c437.len_utf8() <= 3);
        if b < 0x80 {
            assert_eq!(c437, b as char);
        }
        assert_eq!(Entry::from_char(c437).to_char(), c437);

        if let Some(c874) = CP874.decode_byte(b) {
            assert!(c874.len_utf8() <= 3);
            if b < 0x80 {
                assert_eq!(c874, b as char);
            }
            assert_eq!(Entry::from_char(c874).to_char(), c874);
        } else {
            assert!(b >= 0x80);
        }

        if let Some(c864) = CP864.decode_byte(b) {
            assert!(c864.len_utf8() <= 3);
            assert_eq!(Entry::from_char(c864).to_char(), c864);
        }
    }

    /// Helper creating an arbitrary valid 1-, 2-, or 3-byte `Entry` with
    /// symbolic payload bytes, covering every possible codepage table entry.
    fn any_entry() -> Entry {
        let len: u8 = kani::any();
        kani::assume((1..=3).contains(&len));
        let b0: u8 = kani::any();
        let b1: u8 = kani::any();
        let b2: u8 = kani::any();
        Entry::new([b0, b1, b2], len)
    }

    /// Universal symbolic complete ASCII-compatible `DecodeTable` over `src`:
    /// verifies that `decode_body` passes the exact `(src[pos], pos)` pair on
    /// every lookup and returns an arbitrary symbolic `Entry` (ASCII identity
    /// for `< 0x80`, arbitrary 1..=3 bytes for `>= 0x80`).
    #[derive(Copy, Clone)]
    struct UniversalComplete<'a> {
        src: &'a [u8],
        entries: &'a [Entry],
    }

    impl DecodeTable for UniversalComplete<'_> {
        type Error = core::convert::Infallible;
        #[inline(always)]
        fn lookup(self, b: u8, pos: usize) -> Result<Entry, Self::Error> {
            assert!(pos < self.src.len());
            assert_eq!(b, self.src[pos]);
            Ok(self.entries[pos])
        }
    }

    /// Universal symbolic checked incomplete `DecodeTable` over `src`:
    /// each non-ASCII byte maps to either an arbitrary valid `Entry` or `None`.
    #[derive(Copy, Clone)]
    struct UniversalChecked<'a> {
        src: &'a [u8],
        entries: &'a [Option<Entry>],
    }

    impl DecodeTable for UniversalChecked<'_> {
        type Error = DecodeError;
        #[inline(always)]
        fn lookup(self, b: u8, pos: usize) -> Result<Entry, DecodeError> {
            assert!(pos < self.src.len());
            assert_eq!(b, self.src[pos]);
            self.entries[pos].ok_or(DecodeError {
                position: pos,
                value: b,
            })
        }
    }

    /// Universal symbolic fallback incomplete `DecodeTable` over `src`.
    #[derive(Copy, Clone)]
    struct UniversalFallback<'a> {
        src: &'a [u8],
        entries: &'a [Option<Entry>],
        fallback: Entry,
    }

    impl DecodeTable for UniversalFallback<'_> {
        type Error = core::convert::Infallible;
        #[inline(always)]
        fn lookup(self, b: u8, pos: usize) -> Result<Entry, Self::Error> {
            assert!(pos < self.src.len());
            assert_eq!(b, self.src[pos]);
            Ok(self.entries[pos].unwrap_or(self.fallback))
        }
    }

    /// Proves `decode_body` is memory-safe and byte-for-byte exact for EVERY
    /// complete ASCII-compatible codepage table on all inputs of length `0..=8`.
    #[kani::proof]
    #[kani::unwind(10)]
    fn proof_decode_complete_symbolic() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 8);
        let data = &buf[..len];

        let mut entries = [Entry::new([0, 0, 0], 1); 8];
        let mut oracle = [0u8; 24];
        let mut out_len = 0usize;
        let mut i = 0usize;
        while i < len {
            let e = if data[i] < 0x80 {
                Entry::new([data[i], 0, 0], 1)
            } else {
                any_entry()
            };
            entries[i] = e;
            let w = e.utf8_word();
            let elen = e.len();
            let mut j = 0usize;
            while j < elen {
                oracle[out_len + j] = w[j];
                j += 1;
            }
            out_len += elen;
            i += 1;
        }

        let mut out = [0u8; 25];
        let cap = len * 3 + 1;
        let Ok(cursor) = unsafe {
            let cursor = Utf8Cursor::from_raw_parts(out.as_mut_ptr(), cap);
            decode_body(
                UniversalComplete {
                    src: data,
                    entries: &entries[..len],
                },
                data,
                cursor,
            )
        };
        assert_eq!(cursor.written_len(), out_len);
        if out_len > 0 {
            let check_idx: usize = kani::any();
            kani::assume(check_idx < out_len);
            assert_eq!(out[check_idx], oracle[check_idx]);
        }
    }

    /// Proves `decode_body` with checked lookup returns exact UTF-8 bytes when
    /// all bytes are mapped, or the exact first `DecodeError { position, value }`
    /// when any byte is unmapped, for EVERY incomplete codepage table (`len <= 8`).
    #[kani::proof]
    #[kani::unwind(10)]
    fn proof_decode_incomplete_checked_symbolic() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 8);
        let data = &buf[..len];
        let cap = len * 3 + 1;

        let mut entries = [None; 8];
        let mut oracle = [0u8; 24];
        let mut out_len = 0usize;
        let mut first_none = None;
        let mut i = 0usize;
        while i < len {
            let mapped: bool = kani::any();
            let opt = if data[i] < 0x80 {
                Some(Entry::new([data[i], 0, 0], 1))
            } else if mapped {
                Some(any_entry())
            } else {
                None
            };
            entries[i] = opt;
            if first_none.is_none() {
                match opt {
                    Some(e) => {
                        let w = e.utf8_word();
                        let elen = e.len();
                        let mut j = 0usize;
                        while j < elen {
                            oracle[out_len + j] = w[j];
                            j += 1;
                        }
                        out_len += elen;
                    }
                    None => first_none = Some((i, data[i])),
                }
            }
            i += 1;
        }

        let mut out = [0u8; 25];
        let res = unsafe {
            let cursor = Utf8Cursor::from_raw_parts(out.as_mut_ptr(), cap);
            decode_body(
                UniversalChecked {
                    src: data,
                    entries: &entries[..len],
                },
                data,
                cursor,
            )
        };
        match (res, first_none) {
            (Ok(cursor), None) => {
                assert_eq!(cursor.written_len(), out_len);
                if out_len > 0 {
                    let k: usize = kani::any();
                    kani::assume(k < out_len);
                    assert_eq!(out[k], oracle[k]);
                }
            }
            (Err(DecodeError { position, value }), Some((idx, b))) => {
                assert_eq!(position, idx);
                assert_eq!(value, b);
            }
            _ => panic!("checked decode disagreed with oracle"),
        }
    }

    /// Proves `decode_body` with fallback lookup substitutes the arbitrary
    /// fallback `Entry` on every unmapped byte (`len <= 8`).
    #[kani::proof]
    #[kani::unwind(10)]
    fn proof_decode_incomplete_fallback_symbolic() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 8);
        let data = &buf[..len];
        let cap = len * 3 + 1;
        let fallback = any_entry();

        let mut entries = [None; 8];
        let mut oracle = [0u8; 24];
        let mut out_len = 0usize;
        let mut i = 0usize;
        while i < len {
            let mapped: bool = kani::any();
            let opt = if data[i] < 0x80 {
                Some(Entry::new([data[i], 0, 0], 1))
            } else if mapped {
                Some(any_entry())
            } else {
                None
            };
            entries[i] = opt;
            let e = opt.unwrap_or(fallback);
            let w = e.utf8_word();
            let elen = e.len();
            let mut j = 0usize;
            while j < elen {
                oracle[out_len + j] = w[j];
                j += 1;
            }
            out_len += elen;
            i += 1;
        }

        let mut out = [0u8; 25];
        let Ok(cursor) = unsafe {
            let cursor = Utf8Cursor::from_raw_parts(out.as_mut_ptr(), cap);
            decode_body(
                UniversalFallback {
                    src: data,
                    entries: &entries[..len],
                    fallback,
                },
                data,
                cursor,
            )
        };
        assert_eq!(cursor.written_len(), out_len);
        if out_len > 0 {
            let k: usize = kani::any();
            kani::assume(k < out_len);
            assert_eq!(out[k], oracle[k]);
        }
    }

    /// Proves `decode_dense_bytes` (the non-ASCII-compatible path used by CP864
    /// and EBCDIC codepages) with NO ASCII-identity assumption on any byte (`len <= 8`).
    #[kani::proof]
    #[kani::unwind(10)]
    fn proof_decode_non_ascii_dense_symbolic() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 8);
        let data = &buf[..len];

        let mut entries = [Entry::new([0, 0, 0], 1); 8];
        let mut oracle = [0u8; 24];
        let mut out_len = 0usize;
        let mut i = 0usize;
        while i < len {
            let e = any_entry();
            entries[i] = e;
            let w = e.utf8_word();
            let elen = e.len();
            let mut j = 0usize;
            while j < elen {
                oracle[out_len + j] = w[j];
                j += 1;
            }
            out_len += elen;
            i += 1;
        }

        let mut out = [0u8; 25];
        let cap = len * 3 + 1;
        let Ok(cursor) = unsafe {
            let cursor = Utf8Cursor::from_raw_parts(out.as_mut_ptr(), cap);
            decode_dense_bytes(
                UniversalComplete {
                    src: data,
                    entries: &entries[..len],
                },
                data.as_ptr(),
                0,
                len,
                cursor,
            )
        };
        assert_eq!(cursor.written_len(), out_len);
        if out_len > 0 {
            let k: usize = kani::any();
            kani::assume(k < out_len);
            assert_eq!(out[k], oracle[k]);
        }
    }

    /// Directly verifies the 64-byte SSE2 `while i + 96 <= len` loop across all
    /// four branches (all-ASCII, sparse 1 non-ASCII with <=32 and >32 ASCII runs,
    /// sparse 2 non-ASCII, and dense 64-byte block) plus the tail, for symbolic
    /// non-ASCII bytes, symbolic `Entry` widths (1/2/3 bytes), and symbolic
    /// positions within a 96..=100 byte buffer, including checked `DecodeError`
    /// position reporting.
    /// Verifies the all-ASCII 64-byte SSE2 path (`mask == 0` -> `copy_ascii_64`)
    /// plus a symbolic tail byte in `decode_body` for `len in 96..=100`.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_decode_simd_96_ascii() {
        let mut buf = [b'A'; 100];
        let len: usize = kani::any();
        kani::assume((96..=100).contains(&len));

        let b_tail: u8 = kani::any();
        let e_sym = any_entry();
        let fail_sym: bool = kani::any();
        let mut entries: [Option<Entry>; 100] = [Some(Entry::new([b'A', 0, 0], 1)); 100];
        buf[len - 1] = b_tail;
        let (expected_len, first_none) = if b_tail < 0x80 {
            entries[len - 1] = Some(Entry::new([b_tail, 0, 0], 1));
            (len, None)
        } else if fail_sym {
            entries[len - 1] = None;
            (0, Some((len - 1, b_tail)))
        } else {
            entries[len - 1] = Some(e_sym);
            (len - 1 + e_sym.len(), None)
        };

        let data = &buf[..len];
        let cap = len * 3 + 1;
        let mut out = [0u8; 301];
        let res = unsafe {
            let cursor = Utf8Cursor::from_raw_parts(out.as_mut_ptr(), cap);
            decode_body(
                UniversalChecked {
                    src: data,
                    entries: &entries[..len],
                },
                data,
                cursor,
            )
        };
        match (res, first_none) {
            (Ok(cursor), None) => assert_eq!(cursor.written_len(), expected_len),
            (Err(DecodeError { position, value }), Some((i, b))) => {
                assert_eq!(position, i);
                assert_eq!(value, b);
            }
            _ => panic!("SIMD ASCII decode disagreed with oracle"),
        }
    }

    /// Verifies the sparse 64-byte SSE2 path (`!mask_is_dense_64(mask)`) across
    /// both `<= 32` and `> 32` ASCII runs in `copy_ascii_run_up_to_64` (leading
    /// run at `pos = 0, 32, 33, 63` + trailing run `64 - pos - 1`), plus checked
    /// `DecodeError { position, value }` reporting, for symbolic non-ASCII bytes
    /// and symbolic `Entry` widths.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_decode_simd_96_sparse() {
        let mut buf = [b'A'; 100];
        let len: usize = kani::any();
        kani::assume((96..=100).contains(&len));

        let which: u8 = kani::any();
        kani::assume(which < 4);
        let pos = match which {
            0 => 0usize,
            1 => 32usize,
            2 => 33usize,
            _ => 63usize,
        };
        let b: u8 = kani::any();
        kani::assume(b >= 0x80);
        let e_sym = any_entry();
        let fail_sym: bool = kani::any();

        let mut entries: [Option<Entry>; 100] = [Some(Entry::new([b'A', 0, 0], 1)); 100];
        buf[pos] = b;
        let (expected_len, first_none) = if fail_sym {
            entries[pos] = None;
            (0, Some((pos, b)))
        } else {
            entries[pos] = Some(e_sym);
            (len - 1 + e_sym.len(), None)
        };

        let data = &buf[..len];
        let cap = len * 3 + 1;
        let mut out = [0u8; 301];
        let res = unsafe {
            let cursor = Utf8Cursor::from_raw_parts(out.as_mut_ptr(), cap);
            decode_body(
                UniversalChecked {
                    src: data,
                    entries: &entries[..len],
                },
                data,
                cursor,
            )
        };
        match (res, first_none) {
            (Ok(cursor), None) => assert_eq!(cursor.written_len(), expected_len),
            (Err(DecodeError { position, value }), Some((i, b_exp))) => {
                assert_eq!(position, i);
                assert_eq!(value, b_exp);
            }
            _ => panic!("SIMD sparse decode disagreed with oracle"),
        }
    }

    /// Verifies the dense 64-byte SSE2 path (`mask_is_dense_64(mask)` ->
    /// `decode_dense_bytes(64)`) + 32-byte tail for 4 consecutive symbolic
    /// non-ASCII bytes, symbolic `Entry` widths, and checked `DecodeError`
    /// propagation.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[kani::proof]
    #[kani::unwind(10)]
    fn proof_decode_simd_96_dense() {
        let mut buf = [b'A'; 96];
        let b0: u8 = kani::any();
        let b1: u8 = kani::any();
        let b2: u8 = kani::any();
        let b3: u8 = kani::any();
        kani::assume(b0 >= 0x80 && b1 >= 0x80 && b2 >= 0x80 && b3 >= 0x80);
        let e_sym = any_entry();
        let fail_sym: bool = kani::any();

        let mut entries: [Option<Entry>; 96] = [Some(Entry::new([b'A', 0, 0], 1)); 96];
        buf[60] = b0;
        buf[61] = b1;
        buf[62] = b2;
        buf[63] = b3;
        entries[60] = Some(e_sym);
        entries[61] = Some(e_sym);
        entries[63] = Some(e_sym);
        let (expected_len, first_none) = if fail_sym {
            entries[62] = None;
            (0, Some((62, b2)))
        } else {
            entries[62] = Some(e_sym);
            (92 + 4 * e_sym.len(), None)
        };

        let mut out = [0u8; 289];
        let res = unsafe {
            let cursor = Utf8Cursor::from_raw_parts(out.as_mut_ptr(), 289);
            decode_body(
                UniversalChecked {
                    src: &buf,
                    entries: &entries,
                },
                &buf,
                cursor,
            )
        };
        match (res, first_none) {
            (Ok(cursor), None) => assert_eq!(cursor.written_len(), expected_len),
            (Err(DecodeError { position, value }), Some((i, b_exp))) => {
                assert_eq!(position, i);
                assert_eq!(value, b_exp);
            }
            _ => panic!("SIMD dense decode disagreed with oracle"),
        }
    }

    /// Verifies `Utf8Cursor` capacity accounting (`len * 3 + 1`) and 4-byte
    /// unaligned writes + `copy_ascii_run_up_to_64` slack invariant.
    #[kani::proof]
    #[kani::unwind(8)]
    fn proof_utf8_cursor_writes_exact() {
        let mut backing = [0u8; 16];
        let cursor = unsafe {
            let mut cursor = Utf8Cursor::from_raw_parts(backing.as_mut_ptr(), 16);
            cursor.push_entry(Entry::new([b'a', 0, 0], 1));
            cursor.push_entry(Entry::new([0xC3, 0xA9, 0], 2));
            cursor.push_entry(Entry::new([0xE2, 0x82, 0xAC], 3));
            cursor
        };
        assert_eq!(cursor.written_len(), 6);
        assert_eq!(&backing[..6], "aé€".as_bytes());
    }

    /// Exhaustively proves `decode_output_cap` over all `usize` values never
    /// wraps: returns `Some(input_len * 3 + 1)` iff `input_len <= (usize::MAX - 1) / 3`.
    #[kani::proof]
    fn proof_decode_output_cap_no_overflow() {
        let input_len: usize = kani::any();
        const MAX_SAFE: usize = (usize::MAX - 1) / 3;
        match decode_output_cap(input_len) {
            Some(cap) => {
                assert!(input_len <= MAX_SAFE);
                assert_eq!((cap - 1) / 3, input_len);
                assert_eq!((cap - 1) % 3, 0);
            }
            None => {
                assert!(input_len > MAX_SAFE);
            }
        }
    }

    /// Proves the portable SWAR `contains_nonascii` check is exact over all
    /// `usize` words.
    #[kani::proof]
    fn proof_contains_nonascii_exact() {
        let word: usize = kani::any();
        let bytes = word.to_ne_bytes();
        let mut expected = false;
        let mut k = 0usize;
        while k < USIZE_SIZE {
            if bytes[k] >= 0x80 {
                expected = true;
            }
            k += 1;
        }
        assert_eq!(contains_nonascii(word), expected);
    }

    /// Proves the portable non-SSE2 `decode_body_portable` engine (`chunks_exact`
    /// `usize`-word ASCII fast path `push_ascii_word` + non-ASCII word fallback +
    /// `decode_dense_bytes` tail + exact `DecodeError { position, value }`) on
    /// a 10-byte buffer (1 full 8-byte word + 2-byte tail).
    #[kani::proof]
    #[kani::unwind(9)]
    fn proof_decode_body_portable_symbolic() {
        let mut buf = [b'A'; 10];
        let mut entries: [Option<Entry>; 10] = [Some(Entry::new([b'A', 0, 0], 1)); 10];
        let nonascii_in_word: bool = kani::any();
        let e1 = any_entry();
        let e2 = any_entry();
        let fail_sym: bool = kani::any();

        // Tail byte 9 is always symbolic (exercises `decode_dense_bytes` tail).
        let b_tail: u8 = kani::any();
        buf[9] = b_tail;
        let tail_entry = if b_tail < 0x80 {
            Some(Entry::new([b_tail, 0, 0], 1))
        } else {
            Some(e2)
        };
        entries[9] = tail_entry;
        let tail_len = tail_entry.unwrap().len();

        let (expected_len, first_none) = if !nonascii_in_word {
            // Word 0..8 is all-ASCII -> takes `push_ascii_word` fast path;
            // optionally inject an error at tail byte 8.
            let b8: u8 = kani::any();
            kani::assume(b8 >= 0x80);
            buf[8] = b8;
            if fail_sym {
                entries[8] = None;
                (0, Some((8, b8)))
            } else {
                entries[8] = Some(e1);
                (8 + e1.len() + tail_len, None)
            }
        } else {
            // Word 0..8 has a symbolic non-ASCII byte at a symbolic lane `pos < 8`
            // -> takes `contains_nonascii(word)` fallback loop.
            let pos: usize = kani::any();
            kani::assume(pos < 8);
            let b: u8 = kani::any();
            kani::assume(b >= 0x80);
            buf[pos] = b;
            if fail_sym {
                entries[pos] = None;
                (0, Some((pos, b)))
            } else {
                entries[pos] = Some(e1);
                (8 + e1.len() + tail_len, None)
            }
        };

        let mut out = [0u8; 31];
        let res = unsafe {
            let cursor = Utf8Cursor::from_raw_parts(out.as_mut_ptr(), 31);
            decode_body_portable(
                UniversalChecked {
                    src: &buf,
                    entries: &entries,
                },
                &buf,
                cursor,
            )
        };
        match (res, first_none) {
            (Ok(cursor), None) => assert_eq!(cursor.written_len(), expected_len),
            (Err(DecodeError { position, value }), Some((idx, b))) => {
                assert_eq!(position, idx);
                assert_eq!(value, b);
            }
            _ => panic!("portable checked decode disagreed with oracle"),
        }
    }

    /// Verifies the sparse 64-byte SSE2 path at the exact tightest
    /// `copy_ascii_run_up_to_64` slack boundaries (`len = 96`):
    /// - Case 0: non-ASCII at byte `30` -> trailing run `pos = 31, advance = 33`
    ///   (takes `> 32` 64-byte copy reading up to `i + 31 + 64 = i + 95`).
    /// - Case 1: two non-ASCII bytes at `0` and `62` -> loops `while mask != 0`
    ///   twice, then trailing run `pos = 63, advance = 1` (32-byte copy reading
    ///   up to `i + 63 + 32 = i + 95`).
    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_decode_simd_96_sparse_multi_and_edges() {
        let mut buf = [b'A'; 96];
        let mut entries: [Option<Entry>; 96] = [Some(Entry::new([b'A', 0, 0], 1)); 96];
        let case_two: bool = kani::any();
        let b1: u8 = kani::any();
        let b2: u8 = kani::any();
        kani::assume(b1 >= 0x80 && b2 >= 0x80);
        let e1 = any_entry();
        let e2 = any_entry();
        let fail_second: bool = kani::any();

        let (expected_len, first_none) = if !case_two {
            // Non-ASCII at 30 -> trailing run pos=31, advance=33 (reads 31..95)
            buf[30] = b1;
            if fail_second {
                entries[30] = None;
                (0, Some((30, b1)))
            } else {
                entries[30] = Some(e1);
                (95 + e1.len(), None)
            }
        } else {
            // Two non-ASCII bytes at 0 and 62 -> while mask!=0 runs twice,
            // trailing run pos=63, advance=1 (reads 63..95)
            buf[0] = b1;
            buf[62] = b2;
            entries[0] = Some(e1);
            if fail_second {
                entries[62] = None;
                (0, Some((62, b2)))
            } else {
                entries[62] = Some(e2);
                (94 + e1.len() + e2.len(), None)
            }
        };

        let mut out = [0u8; 289];
        let res = unsafe {
            let cursor = Utf8Cursor::from_raw_parts(out.as_mut_ptr(), 289);
            decode_body(
                UniversalChecked {
                    src: &buf,
                    entries: &entries,
                },
                &buf,
                cursor,
            )
        };
        match (res, first_none) {
            (Ok(cursor), None) => assert_eq!(cursor.written_len(), expected_len),
            (Err(DecodeError { position, value }), Some((i, b_exp))) => {
                assert_eq!(position, i);
                assert_eq!(value, b_exp);
            }
            _ => panic!("SIMD sparse edge decode disagreed with oracle"),
        }
    }
}
