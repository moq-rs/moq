//! The Huffman code of HPACK (RFC 7541, B), which QPACK has too. We only read it: whoever
//! writes a header may leave it out.

/// How many bits the code of each byte has. The last one is for the end of the string.
///
/// The code is a canonical one, so this says all of it: the codes of one length are numbers in
/// a row, in the order of their bytes, and the longer codes follow the shorter ones.
#[rustfmt::skip]
const LENGTHS: [u8; 257] = [
    13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28,
    28, 28, 28, 28, 28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 28,
    6, 10, 10, 12, 13, 6, 8, 11, 10, 10, 8, 11, 8, 6, 6, 6,
    5, 5, 5, 6, 6, 6, 6, 6, 6, 6, 7, 8, 15, 6, 12, 10,
    13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
    7, 7, 7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6,
    15, 5, 6, 5, 6, 5, 6, 6, 6, 5, 7, 7, 6, 6, 6, 5,
    6, 7, 6, 5, 5, 6, 7, 7, 7, 7, 7, 15, 11, 14, 13, 28,
    20, 22, 20, 20, 22, 22, 22, 23, 22, 23, 23, 23, 23, 23, 24, 23,
    24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23, 22, 23, 23, 24,
    22, 21, 20, 22, 22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23,
    21, 21, 22, 21, 23, 22, 23, 23, 20, 22, 22, 22, 23, 22, 22, 23,
    26, 26, 20, 19, 22, 23, 22, 25, 26, 26, 26, 27, 27, 26, 24, 25,
    19, 21, 26, 27, 27, 26, 27, 24, 21, 21, 26, 26, 28, 27, 27, 27,
    20, 24, 20, 21, 22, 21, 21, 23, 22, 22, 25, 25, 24, 24, 26, 23,
    26, 27, 26, 26, 27, 27, 27, 27, 27, 28, 27, 27, 27, 27, 27, 26,
    30,
];

const LONGEST: usize = 30;

/// The number of the end of a string, which must not be in it.
const END: u16 = 256;

/// All codes of one length.
#[derive(Debug, Clone, Copy)]
struct Row {
    first: u32,
    count: u32,
    /// Where they begin in `Code::order`.
    index: usize,
}

struct Code {
    rows: [Row; LONGEST + 1],
    /// The bytes in the order of their codes.
    order: [u16; LENGTHS.len()],
}

const CODE: Code = {
    let row = Row {
        first: 0,
        count: 0,
        index: 0,
    };
    let mut code = Code {
        rows: [row; LONGEST + 1],
        order: [0; LENGTHS.len()],
    };
    let (mut length, mut next, mut index) = (1, 0, 0);
    while length <= LONGEST {
        next <<= 1;
        code.rows[length].first = next;
        code.rows[length].index = index;
        let mut byte = 0;
        while byte < LENGTHS.len() {
            if LENGTHS[byte] as usize == length {
                code.order[index] = byte as u16;
                code.rows[length].count += 1;
                index += 1;
                next += 1;
            }
            byte += 1;
        }
        length += 1;
    }
    code
};

static CODES: Code = CODE;

/// `None`: this is not such a string.
pub(super) fn decode(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(bytes.len() * 2);
    let (mut code, mut length) = (0_u32, 0);
    for byte in bytes {
        for bit in (0..8).rev() {
            code = code << 1 | u32::from(byte >> bit & 1);
            length += 1;
            let row = &CODES.rows[length]; // Every code of 30 bits is there.
            let number = code.wrapping_sub(row.first);
            if number < row.count {
                match CODES.order[row.index + number as usize] {
                    END => return None,
                    byte => decoded.push(byte as u8),
                }
                (code, length) = (0, 0);
            }
        }
    }
    // The last byte is filled with ones, the begin of the code for the end.
    (length < 8 && code == (1 << length) - 1).then_some(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All codes are there, and none of them begins another one.
    #[test]
    fn the_code_is_complete() {
        let share = |length: &u8| 1_u64 << (LONGEST - usize::from(*length));
        assert_eq!(LENGTHS.iter().map(share).sum::<u64>(), 1 << LONGEST);
    }

    /// RFC 7541, C.4 and C.6.
    #[test]
    fn examples_of_the_rfc() {
        for (bytes, text) in [
            (
                &b"\xf1\xe3\xc2\xe5\xf2\x3a\x6b\xa0\xab\x90\xf4\xff"[..],
                "www.example.com",
            ),
            (b"\xa8\xeb\x10\x64\x9c\xbf", "no-cache"),
            (b"\x25\xa8\x49\xe9\x5b\xa9\x7d\x7f", "custom-key"),
            (b"\x25\xa8\x49\xe9\x5b\xb8\xe8\xb4\xbf", "custom-value"),
            (b"\x64\x02", "302"),
            (b"\xae\xc3\x77\x1a\x4b", "private"),
            (b"", ""),
        ] {
            assert_eq!(decode(bytes), Some(text.as_bytes().to_vec()), "{text}");
        }
    }

    #[test]
    fn strings_that_are_wrong() {
        // Too much at the end, zeros at the end, and the code for the end itself.
        assert_eq!(decode(b"\x64\x02\xff"), None);
        assert_eq!(decode(b"\x00"), None);
        assert_eq!(decode(b"\xff\xff\xff\xff"), None);
    }

    /// Each byte there and back.
    #[test]
    fn every_byte() {
        for byte in 0..=255_u8 {
            let length = usize::from(LENGTHS[usize::from(byte)]);
            let row = CODES.rows[length];
            let order = &CODES.order[row.index..][..row.count as usize];
            let number = order.iter().position(|other| *other == u16::from(byte));
            let code = u64::from(row.first) + number.unwrap() as u64;
            // The rest is filled with ones.
            let bits = length.div_ceil(8) * 8;
            let filled = (code + 1) << (bits - length);
            let bytes = (filled - 1).to_be_bytes();
            assert_eq!(decode(&bytes[8 - bits / 8..]), Some(vec![byte]));
        }
    }
}
