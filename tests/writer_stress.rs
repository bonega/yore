//! Bounded differential stress test for the bulk decode/encode cursors
//! (`Utf8Cursor` and `EncodeCursor`).
//!
//! Mirrors the `decode_byte` / `encode_char` fuzz oracles over a small,
//! deterministic input space so it is cheap enough to run under Miri. It walks
//! input lengths across the 64B/96B SSE2 windows, stack-vs-heap crossover, and
//! exact-tail writes for complete, incomplete (strict + lossy + custom
//! fallback), and nonstandard-ASCII codepages.

use yore::code_pages::{CP1252, CP437, CP864, CP874};
use yore::{CodePage, DecodeError};

/// Deterministic byte with a controllable mix of ASCII / extended values so we
/// hit all-ASCII, short/long ASCII prefix, sparse 64B (including >32-byte
/// ASCII runs inside a 64-byte chunk), and dense non-ASCII paths.
fn byte_at(i: usize, kind: u8) -> u8 {
    match kind {
        0 => b'A',                                // all ASCII -> borrowed fast path
        1 => 0xE0u8.wrapping_add((i % 32) as u8), // all extended -> dense path
        2 => {
            if i % 11 == 5 {
                0xA1 // sparse ~9% non-ASCII -> sparse 64B path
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
    // plus targeted boundary lengths across the 64B/96B SIMD windows and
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

    // Verify 1-, 2-, 3-, and 4-byte custom fallback chars across SIMD & stack/heap cutoffs.
    for len in [17, 100, 520] {
        let data: Vec<u8> = (0..len).map(|i| byte_at(i, 5)).collect();
        for fb in ['?', 'é', '€', '🦀'] {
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
    // to verify exact error offset reporting in every branch (64B sparse, dense,
    // 8-byte unrolled tail, scalar tail, and final byte).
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

fn check_encode_cp874(s: &str) {
    let expected_checked: Result<Vec<u8>, ()> =
        s.chars().map(|c| CP874.encode_char(c).ok_or(())).collect();
    match (CP874.encode(s), expected_checked) {
        (Ok(got), Ok(exp)) => assert_eq!(&*got, exp.as_slice(), "encode len {}", s.len()),
        (Err(_), Err(())) => {}
        (got, exp) => panic!(
            "encode mismatch (len {}): got={:?} exp={:?}",
            s.len(),
            got,
            exp
        ),
    }

    let expected_lossy: Vec<u8> = s
        .chars()
        .map(|c| CP874.encode_char(c).unwrap_or(b'?'))
        .collect();
    assert_eq!(
        &*CP874.encode_lossy(s, b'?'),
        expected_lossy.as_slice(),
        "encode_lossy len {}",
        s.len()
    );

    // Also exercise the `&dyn CodePage` trait object dispatch path.
    let dyn_cp: &dyn CodePage = &CP874;
    assert_eq!(
        &*dyn_cp.encode_lossy(s, b'?'),
        expected_lossy.as_slice(),
        "dyn encode_lossy len {}",
        s.len()
    );
}

#[test]
fn bulk_encode_matches_char_oracle() {
    // 1. Round-trip every mapped byte through decode_byte -> encode_char.
    for b in 0u8..=255 {
        let ch = CP437.decode_byte(b);
        assert_eq!(CP437.encode_char(ch), Some(b), "CP437 byte {b}");
        if let Some(ch) = CP874.decode_byte(b) {
            assert_eq!(CP874.encode_char(ch), Some(b), "CP874 byte {b}");
        }
        if let Some(ch) = CP864.decode_byte(b) {
            // CP864 maps some bytes to duplicate chars; encode_char must at least succeed.
            assert!(CP864.encode_char(ch).is_some(), "CP864 byte {b}");
        }
        let ch1252 = CP1252.decode_byte(b);
        assert_eq!(CP1252.encode_char(ch1252), Some(b), "CP1252 byte {b}");
    }

    // 2. Targeted strings exercising 2/3/4-byte UTF-8 chars straddling 64B/96B
    //    SIMD boundaries, >32B ASCII runs, dense non-ASCII, and stack/heap cutoffs.
    let mut cases: Vec<String> = vec![
        String::new(),
        "hello world".into(),
        "é".into(),        // unmapped 2-byte in CP874
        "\u{00A0}".into(), // mapped 2-byte in CP874
        "ส".into(),        // mapped 3-byte in CP874
        "🦀".into(),       // unmapped 4-byte
    ];

    // 2-, 3-, and 4-byte chars straddling every offset 58..=66 inside a >96-byte string.
    for prefix in [
        0usize, 1, 15, 31, 32, 33, 58, 59, 60, 61, 62, 63, 64, 65, 95,
    ] {
        for ch in ['\u{00A0}', 'ส', '🦀', 'é'] {
            let mut s = "a".repeat(prefix);
            s.push(ch);
            s.push_str(&"b".repeat(100));
            cases.push(s);
        }
    }

    // Sparse mixed 2-byte + 3-byte + >32-byte ASCII runs across stack (<=512) and heap (>512).
    for reps in [1usize, 3, 10, 16] {
        let mut s = String::new();
        for r in 0..reps {
            s.push_str(&"A".repeat(40));
            s.push(if r % 2 == 0 { 'ส' } else { '\u{00A0}' });
        }
        cases.push(s);
    }

    // Dense 2-byte, 3-byte, and 4-byte strings across stack & heap cutoffs.
    for count in [1usize, 10, 40, 175, 220] {
        cases.push("\u{00A0}".repeat(count));
        cases.push("ส".repeat(count));
        cases.push("🦀".repeat(count));
    }

    // Error at start, middle, and tail past the 512-byte stack cutoff.
    for err_prefix in [0usize, 63, 250, 511, 512, 550] {
        let mut s = "a".repeat(err_prefix);
        s.push('ส');
        s.push('🦀');
        s.push_str(&"z".repeat(40));
        cases.push(s);
    }

    for s in &cases {
        check_encode_cp874(s);
    }
}
