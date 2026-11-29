//! Bounded differential stress test for the bulk decode path (`Utf8Cursor`).
//!
//! Mirrors the `decode_byte` fuzz oracle but over a small, deterministic input
//! space so it is cheap enough to run under Miri. It walks input lengths across
//! the SIMD 16B/64B loop boundaries, stack-vs-heap crossover, and exact-tail
//! writes for complete, incomplete (strict + lossy + custom fallback), and
//! nonstandard-ASCII codepages.

use yore::code_pages::{CP437, CP864, CP874};
use yore::DecodeError;

/// Deterministic byte with a controllable mix of ASCII / extended values so we
/// hit all-ASCII, short/long ASCII prefix, sparse 16B/64B (including >32-byte
/// ASCII runs inside a 64-byte chunk), and dense non-ASCII paths.
fn byte_at(i: usize, kind: u8) -> u8 {
    match kind {
        0 => b'A',                                // all ASCII -> borrowed fast path
        1 => 0xE0u8.wrapping_add((i % 32) as u8), // all extended -> dense path
        2 => {
            if i % 11 == 5 {
                0xA1 // sparse ~9% non-ASCII -> sparse 16B/64B paths
            } else {
                b'A' + (i % 26) as u8
            }
        }
        3 => {
            // Long ASCII run (>32 bytes) inside a 64-byte chunk + non-ASCII at end
            if i == 0 || i == 50 || i == 63 || (i > 64 && i.is_multiple_of(40)) {
                0xA1
            } else {
                b'a'
            }
        }
        4 => {
            // Long ASCII prefix (>= 32 bytes) followed by mixed/extended bytes
            if i < 40 {
                b'A' + (i % 26) as u8
            } else if i.is_multiple_of(7) {
                0xA2
            } else {
                b'z'
            }
        }
        _ => i as u8, // full 0..256 sweep (includes None bytes for CP874)
    }
}

fn check_complete(data: &[u8]) {
    let built: String = data.iter().map(|&b| CP437.decode_byte(b)).collect();
    let bulk = CP437.decode(data);
    assert_eq!(built.as_str(), &*bulk, "len {}", data.len());
    assert!(std::str::from_utf8(bulk.as_bytes()).is_ok());
}

fn check_incomplete(data: &[u8]) {
    let mut built = String::new();
    let mut first_none = None;
    for (i, &b) in data.iter().enumerate() {
        match CP874.decode_byte(b) {
            Some(c) => built.push(c),
            None => {
                first_none = Some((i, b));
                break;
            }
        }
    }
    match (CP874.decode(data), first_none) {
        (Ok(s), None) => assert_eq!(built.as_str(), &*s, "len {}", data.len()),
        (Err(DecodeError { position, value }), Some((i, b))) => {
            assert_eq!(position, i, "err position mismatch for len {}", data.len());
            assert_eq!(value, b, "err value mismatch for len {}", data.len());
        }
        (bulk, fb) => panic!(
            "disagree (len {}): bulk={:?} first_none={:?}",
            data.len(),
            bulk.map(|c| c.into_owned()),
            fb
        ),
    }
    let lossy: String = data
        .iter()
        .map(|&b| CP874.decode_byte(b).unwrap_or('\u{FFFD}'))
        .collect();
    assert_eq!(lossy.as_str(), &*CP874.decode_lossy(data));

    let custom: String = data
        .iter()
        .map(|&b| CP874.decode_byte(b).unwrap_or('?'))
        .collect();
    assert_eq!(
        custom.as_str(),
        &*CP874.decode_lossy_fallback(data, '?'),
        "fallback len {}",
        data.len()
    );
}

fn check_nonstandard_ascii(data: &[u8]) {
    // CP864 remaps 0x25 even inside an all-ASCII usize word, forcing the
    // non-ASCII decode branch; keep it in the oracle.
    let built: String = data
        .iter()
        .map(|&b| CP864.decode_byte(b).unwrap_or('\u{FFFD}'))
        .collect();
    assert_eq!(built.as_str(), &*CP864.decode_lossy(data));
}

#[test]
fn bulk_decode_matches_per_byte_oracle() {
    // Exhaustive small lengths up to 40 (matching the original Miri budget),
    // plus targeted boundary lengths across the 16B/64B/96B SIMD windows and
    // the 64B (32-bit) / 512B (64-bit) stack-buffer cutoffs.
    let mut lengths: Vec<usize> = (0..=40).collect();
    lengths.extend_from_slice(&[63, 64, 65, 95, 96, 97, 129, 512, 513]);
    for len in lengths {
        for kind in 0..=5u8 {
            let data: Vec<u8> = (0..len).map(|i| byte_at(i, kind)).collect();
            check_complete(&data);
            check_incomplete(&data);
            if len <= 65 {
                check_nonstandard_ascii(&data);
            }
        }
    }

    // Verify 1-, 2-, and 3-byte custom fallback chars across SIMD & stack/heap cutoffs.
    for len in [17, 100, 520] {
        let data: Vec<u8> = (0..len).map(|i| byte_at(i, 5)).collect();
        for fb in ['?', 'é', '€'] {
            let expected: String = data
                .iter()
                .map(|&b| CP874.decode_byte(b).unwrap_or(fb))
                .collect();
            assert_eq!(expected.as_str(), &*CP874.decode_lossy_fallback(&data, fb));
        }
    }
}

#[test]
fn all_bytes_single_and_padded() {
    // Every byte value alone, and every byte value appended after a full ASCII
    // word or 64-byte ASCII prefix.
    for b in 0u8..=255 {
        check_complete(&[b]);
        check_incomplete(&[b]);

        let mut padded = vec![b'A'; 8];
        padded.push(b);
        check_complete(&padded);
        check_incomplete(&padded);
        check_nonstandard_ascii(&padded);
    }

    // Undefined byte at every position across a 100-byte sparse and dense buffer
    // to verify exact error offset reporting in every branch (prefix, 64B sparse,
    // 16B sparse, dense, exact tail, and final byte).
    for err_pos in [0, 1, 7, 15, 16, 31, 32, 48, 63, 64, 65, 95, 98, 99] {
        let mut sparse = vec![b'A'; 100];
        sparse[0] = 0xA1;
        sparse[err_pos] = 0xFF;
        check_incomplete(&sparse);

        let mut dense = vec![0xA1u8; 100];
        dense[err_pos] = 0xFF;
        check_incomplete(&dense);
    }

    // Undefined byte past the 512-byte stack buffer cutoff (heap path).
    let mut large = vec![b'A'; 600];
    large[10] = 0xA1;
    large[550] = 0xFF;
    check_incomplete(&large);
}
