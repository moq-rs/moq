//! The variable-length integer of QUIC (RFC 9000, 16), which HTTP/3 has everywhere.

use bytes::BufMut;

/// There is no larger one.
const MAX: u64 = (1 << 62) - 1;

/// Takes one from the front. `None`: it is not complete, and nothing was taken.
pub(crate) fn read(bytes: &mut &[u8]) -> Option<u64> {
    let first = *bytes.first()?;
    // The first two bits say how long it is.
    let (number, rest) = bytes.split_at_checked(1 << (first >> 6))?;
    *bytes = rest;
    let start = u64::from(first & 0x3f);
    let more = number[1..].iter();
    Some(more.fold(start, |value, byte| value << 8 | u64::from(*byte)))
}

/// In the shortest form.
pub(crate) fn write(buffer: &mut impl BufMut, value: u64) {
    debug_assert!(value <= MAX);
    match value {
        0..0x40 => buffer.put_u8(value as u8),
        0x40..0x4000 => buffer.put_u16(0x4000 | value as u16),
        0x4000..0x4000_0000 => buffer.put_u32(0x8000_0000 | value as u32),
        _ => buffer.put_u64(0xc000_0000_0000_0000 | value.min(MAX)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 9000, A.1.
    #[test]
    fn examples_of_the_rfc() {
        for (bytes, value) in [
            (
                &b"\xc2\x19\x7c\x5e\xff\x14\xe8\x8c"[..],
                151_288_809_941_952_652,
            ),
            (b"\x9d\x7f\x3e\x7d", 494_878_333),
            (b"\x7b\xbd", 15_293),
            (b"\x25", 37),
        ] {
            let mut written = Vec::new();
            write(&mut written, value);
            assert_eq!(written, bytes);
            for length in 0..bytes.len() {
                let mut part = &bytes[..length];
                assert_eq!(read(&mut part), None);
                assert_eq!(part.len(), length);
            }
            let more = [bytes, b"x"].concat();
            let mut more = &more[..];
            assert_eq!((read(&mut more), more), (Some(value), &b"x"[..]));
        }
        // Longer than it has to be.
        assert_eq!(read(&mut &b"\x40\x25"[..]), Some(37));
    }

    #[test]
    fn the_limits_of_each_length() {
        for (value, length) in [
            (0, 1),
            (0x3f, 1),
            (0x40, 2),
            (0x3fff, 2),
            (0x4000, 4),
            (0x3fff_ffff, 4),
            (0x4000_0000, 8),
            (MAX, 8),
        ] {
            let mut written = Vec::new();
            write(&mut written, value);
            assert_eq!(written.len(), length);
            assert_eq!(read(&mut &written[..]), Some(value));
        }
    }
}
