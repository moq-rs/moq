use bytes::BytesMut;

use super::hex;
use crate::error::ParseError;
use crate::moq_varint::{Cursor, write_varint};

/// The examples of both drafts, table "Example Integer Encodings".
const EXAMPLES: [(&str, u64); 8] = [
    ("25", 37),
    ("8025", 37),
    ("bbbd", 15_293),
    ("ed7f3e7d", 226_442_877),
    ("faa1a0e403d8", 2_893_212_287_960),
    ("fc8998abc66bc0", 151_288_809_941_952),
    ("fefa318fa8e3ca11", 70_423_237_261_249_041),
    ("ffffffffffffffffff", u64::MAX),
];

#[test]
fn varint_examples_of_the_draft() {
    for (encoded, value) in EXAMPLES {
        let data = hex(encoded);
        let mut cursor = Cursor::new(&data);
        assert_eq!(cursor.varint(), Ok(value), "{encoded}");
        assert!(cursor.is_empty());
        for cut in 0..data.len() {
            let data = data.slice(..cut);
            assert_eq!(Cursor::new(&data).varint(), Err(ParseError::Underflow));
        }
    }
}

#[test]
fn varint_round_trip_at_every_length() {
    for bits in 0..=64 {
        let limit = if bits == 64 {
            u64::MAX
        } else {
            (1 << bits) - 1
        };
        for value in [limit, limit.saturating_add(1), limit / 3 * 2] {
            let mut buf = BytesMut::new();
            write_varint(&mut buf, value);
            // 7 more bits per byte, but the ninth byte brings 8.
            let used = (64 - value.leading_zeros()).max(1);
            let len = if used > 56 { 9 } else { used.div_ceil(7) };
            assert_eq!(buf.len(), len as usize, "{value}");
            assert_eq!(Cursor::new(&buf.freeze()).varint(), Ok(value));
        }
    }
}

#[test]
fn varint_longer_than_needed() {
    for encoded in [
        "01",
        "8001",
        "c00001",
        "e0000001",
        "f000000001",
        "f80000000001",
        "fc000000000001",
        "fe00000000000001",
        "ff0000000000000001",
    ] {
        assert_eq!(Cursor::new(&hex(encoded)).varint(), Ok(1), "{encoded}");
    }
}
