use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::UnicodeMapping;

/// Build the `impl Encoder`, `ENCODE_PAGE_INDEX`, `ENCODE_PAGES`, and
/// `ENCODE_TABLE` definitions for a codepage.
pub fn build_encoder_internal(name: &str, definition: &UnicodeMapping) -> String {
    let mut populated: BTreeMap<usize, [u8; 64]> = BTreeMap::new();
    for (i, c) in definition.iter().enumerate() {
        let Some(c) = *c else { continue };
        if c.is_ascii() {
            continue;
        }
        assert!(
            i > 0,
            "{}: non-ASCII character U+{:04X} mapped to byte 0x00 (conflicts with unmapped sentinel)",
            name,
            c as u32
        );
        let cp = c as u32;
        assert!(
            cp < 0x10000,
            "{}: codepoint U+{:04X} outside BMP (> 3 UTF-8 bytes)",
            name,
            cp
        );
        let page_num = (cp >> 6) as usize;
        let slot = (cp & 0x3F) as usize;
        let page = populated.entry(page_num).or_insert([0u8; 64]);
        // Keep the lowest byte index when multiple bytes map to the same char.
        if page[slot] == 0 {
            page[slot] = i as u8;
        }
    }

    assert!(
        populated.len() < 256,
        "{}: too many BMP pages ({}) to index with u8",
        name,
        populated.len()
    );

    let mut out = String::new();
    writeln!(out, "impl Encoder for {name} {{").unwrap();
    writeln!(out, "    #[inline(always)]").unwrap();
    writeln!(out, "    fn encode_table(&self) -> &'static EncodeTable {{").unwrap();
    writeln!(out, "        &ENCODE_TABLE").unwrap();
    writeln!(out, "    }}").unwrap();
    writeln!(out, "}}").unwrap();
    writeln!(out).unwrap();

    writeln!(out, "const ENCODE_PAGE_INDEX: [u8; 1024] = {{").unwrap();
    writeln!(out, "    let mut index = [0u8; 1024];").unwrap();
    for (idx, &page_num) in populated.keys().enumerate() {
        writeln!(out, "    index[{page_num}] = {};", idx + 1).unwrap();
    }
    writeln!(out, "    index").unwrap();
    writeln!(out, "}};").unwrap();
    writeln!(out).unwrap();

    writeln!(out, "const ENCODE_PAGES: &[[u8; 64]] = &[").unwrap();
    writeln!(out, "    [0; 64],").unwrap();
    for page in populated.values() {
        write!(out, "    [").unwrap();
        for (k, &b) in page.iter().enumerate() {
            if k > 0 {
                write!(out, ", ").unwrap();
            }
            write!(out, "{b:#04X}").unwrap();
        }
        writeln!(out, "],").unwrap();
    }
    writeln!(out, "];").unwrap();
    writeln!(out).unwrap();

    writeln!(
        out,
        "const ENCODE_TABLE: EncodeTable = EncodeTable::new(&ENCODE_PAGE_INDEX, ENCODE_PAGES);"
    )
    .unwrap();

    out
}
