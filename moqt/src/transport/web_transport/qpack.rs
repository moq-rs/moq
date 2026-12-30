//! Compressed headers (RFC 9204), without the dynamic table: we never allow one, so the peer
//! must not use it, and we do not need the streams for it.

use super::huffman;

/// Name and value. They may have any bytes in them.
pub(super) type Field = (Vec<u8>, Vec<u8>);

/// All headers together may have so many bytes, and 32 more for each of them (RFC 9114, 4.2.2).
/// The peer knows it from our settings.
pub(super) const MAX_SECTION: usize = 16 << 10;

const FIELD_OVERHEAD: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error {
    /// It ends too early, or says something that has no sense.
    Invalid,
    /// It needs the table that we have not allowed.
    Dynamic,
    TooLong,
}

/// Name and value of the static table (RFC 9204, A).
#[rustfmt::skip]
const STATIC: [(&str, &str); 99] = [
    (":authority", ""),
    (":path", "/"),
    ("age", "0"),
    ("content-disposition", ""),
    ("content-length", "0"),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("referer", ""),
    ("set-cookie", ""),
    (":method", "CONNECT"),
    (":method", "DELETE"),
    (":method", "GET"),
    (":method", "HEAD"),
    (":method", "OPTIONS"),
    (":method", "POST"),
    (":method", "PUT"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "103"),
    (":status", "200"),
    (":status", "304"),
    (":status", "404"),
    (":status", "503"),
    ("accept", "*/*"),
    ("accept", "application/dns-message"),
    ("accept-encoding", "gzip, deflate, br"),
    ("accept-ranges", "bytes"),
    ("access-control-allow-headers", "cache-control"),
    ("access-control-allow-headers", "content-type"),
    ("access-control-allow-origin", "*"),
    ("cache-control", "max-age=0"),
    ("cache-control", "max-age=2592000"),
    ("cache-control", "max-age=604800"),
    ("cache-control", "no-cache"),
    ("cache-control", "no-store"),
    ("cache-control", "public, max-age=31536000"),
    ("content-encoding", "br"),
    ("content-encoding", "gzip"),
    ("content-type", "application/dns-message"),
    ("content-type", "application/javascript"),
    ("content-type", "application/json"),
    ("content-type", "application/x-www-form-urlencoded"),
    ("content-type", "image/gif"),
    ("content-type", "image/jpeg"),
    ("content-type", "image/png"),
    ("content-type", "text/css"),
    ("content-type", "text/html; charset=utf-8"),
    ("content-type", "text/plain"),
    ("content-type", "text/plain;charset=utf-8"),
    ("range", "bytes=0-"),
    ("strict-transport-security", "max-age=31536000"),
    ("strict-transport-security", "max-age=31536000; includesubdomains"),
    ("strict-transport-security", "max-age=31536000; includesubdomains; preload"),
    ("vary", "accept-encoding"),
    ("vary", "origin"),
    ("x-content-type-options", "nosniff"),
    ("x-xss-protection", "1; mode=block"),
    (":status", "100"),
    (":status", "204"),
    (":status", "206"),
    (":status", "302"),
    (":status", "400"),
    (":status", "403"),
    (":status", "421"),
    (":status", "425"),
    (":status", "500"),
    ("accept-language", ""),
    ("access-control-allow-credentials", "FALSE"),
    ("access-control-allow-credentials", "TRUE"),
    ("access-control-allow-headers", "*"),
    ("access-control-allow-methods", "get"),
    ("access-control-allow-methods", "get, post, options"),
    ("access-control-allow-methods", "options"),
    ("access-control-expose-headers", "content-length"),
    ("access-control-request-headers", "content-type"),
    ("access-control-request-method", "get"),
    ("access-control-request-method", "post"),
    ("alt-svc", "clear"),
    ("authorization", ""),
    ("content-security-policy", "script-src 'none'; object-src 'none'; base-uri 'none'"),
    ("early-data", "1"),
    ("expect-ct", ""),
    ("forwarded", ""),
    ("if-range", ""),
    ("origin", ""),
    ("purpose", "prefetch"),
    ("server", ""),
    ("timing-allow-origin", "*"),
    ("upgrade-insecure-requests", "1"),
    ("user-agent", ""),
    ("x-forwarded-for", ""),
    ("x-frame-options", "deny"),
    ("x-frame-options", "sameorigin"),
];

// --- Reading

struct Reader<'a> {
    bytes: &'a [u8],
    /// What the headers may still have.
    left: usize,
}

impl Reader<'_> {
    /// A number that begins in the last `bits` bits of the next byte (RFC 7541, 5.1).
    fn number(&mut self, bits: u32) -> Result<usize, Error> {
        let mut next = || {
            let (first, rest) = self.bytes.split_first().ok_or(Error::Invalid)?;
            self.bytes = rest;
            Ok(usize::from(*first))
        };
        let most = (1 << bits) - 1;
        let mut number = next()? & most;
        if number < most {
            return Ok(number);
        }
        // More than anything that we take.
        for shift in [0, 7, 14, 21] {
            let byte = next()?;
            number += (byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(number);
            }
        }
        Err(Error::TooLong)
    }

    /// The bit in front of its length says whether it is in the Huffman code.
    fn string(&mut self, bits: u32) -> Result<Vec<u8>, Error> {
        let first = *self.bytes.first().ok_or(Error::Invalid)?;
        let length = self.number(bits)?;
        let (string, rest) = self.bytes.split_at_checked(length).ok_or(Error::Invalid)?;
        self.bytes = rest;
        if first >> bits & 1 == 0 {
            self.take(length)?;
            return Ok(string.to_vec());
        }
        // The shortest code has 5 bits, so the string cannot be much longer than what is here.
        let string = huffman::decode(string).ok_or(Error::Invalid)?;
        self.take(string.len())?;
        Ok(string)
    }

    fn take(&mut self, count: usize) -> Result<(), Error> {
        self.left = self.left.checked_sub(count).ok_or(Error::TooLong)?;
        Ok(())
    }

    fn entry(&mut self, bits: u32) -> Result<(&'static str, &'static str), Error> {
        let index = self.number(bits)?;
        STATIC.get(index).copied().ok_or(Error::Invalid)
    }

    /// RFC 9204, 4.5.
    fn field(&mut self) -> Result<Option<Field>, Error> {
        let Some(first) = self.bytes.first() else {
            return Ok(None);
        };
        let bit = |bit: u32| first >> bit & 1 != 0;
        self.take(FIELD_OVERHEAD)?;
        // The table of an entry: the static one has a 1.
        if bit(7) {
            if !bit(6) {
                return Err(Error::Dynamic);
            }
            let (name, value) = self.entry(6)?;
            self.take(name.len() + value.len())?;
            return Ok(Some((name.into(), value.into())));
        }
        let name = if bit(6) {
            if !bit(4) {
                return Err(Error::Dynamic);
            }
            let (name, _) = self.entry(4)?;
            self.take(name.len())?;
            name.into()
        } else if bit(5) {
            self.string(3)?
        } else {
            return Err(Error::Dynamic);
        };
        let value = self.string(7)?;
        Ok(Some((name, value)))
    }
}

/// What is in a HEADERS frame.
pub(super) fn decode(bytes: &[u8]) -> Result<Vec<Field>, Error> {
    let mut reader = Reader {
        bytes,
        left: MAX_SECTION,
    };
    // How much of the dynamic table it needs, and where that begins.
    if reader.number(8)? != 0 {
        return Err(Error::Dynamic);
    }
    reader.number(7)?;
    std::iter::from_fn(|| reader.field().transpose()).collect()
}

// --- Writing

fn write_number(buffer: &mut Vec<u8>, flags: u8, bits: u32, number: usize) {
    let most = (1 << bits) - 1;
    if number < most {
        return buffer.push(flags | number as u8);
    }
    buffer.push(flags | most as u8);
    let mut rest = number - most;
    while rest >= 0x80 {
        buffer.push(rest as u8 | 0x80);
        rest >>= 7;
    }
    buffer.push(rest as u8);
}

fn write_string(buffer: &mut Vec<u8>, flags: u8, bits: u32, string: &str) {
    write_number(buffer, flags, bits, string.len());
    buffer.extend_from_slice(string.as_bytes());
}

/// For a HEADERS frame.
pub(crate) fn encode(fields: &[(&str, &str)]) -> Vec<u8> {
    let mut buffer = vec![0, 0]; // It needs no dynamic table.
    for field in fields {
        let (name, value) = *field;
        if let Some(index) = STATIC.iter().position(|entry| entry == field) {
            write_number(&mut buffer, 0b1100_0000, 6, index);
            continue;
        }
        match STATIC.iter().position(|entry| entry.0 == name) {
            Some(index) => write_number(&mut buffer, 0b0101_0000, 4, index),
            None => write_string(&mut buffer, 0b0010_0000, 3, name),
        }
        write_string(&mut buffer, 0, 7, value);
    }
    buffer
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(fields: &[(&str, &str)]) -> Result<Vec<Field>, Error> {
        let bytes = |text: &str| text.as_bytes().to_vec();
        let field = |(name, value): &(&str, &str)| (bytes(name), bytes(value));
        Ok(fields.iter().map(field).collect())
    }

    /// RFC 9204, B.1.
    #[test]
    fn an_example_of_the_rfc() {
        let bytes = b"\x00\x00\x51\x0b/index.html";
        let index = [(":path", "/index.html")];
        assert_eq!(decode(bytes), fields(&index));
        assert_eq!(encode(&index), bytes);
    }

    #[test]
    fn all_ways_to_write_a_field() {
        // From the static table: all of it, and only the name. Then both as text, which may
        // be in the Huffman code.
        let bytes = [
            &b"\x00\x00\xd1\xff\x00"[..],
            b"\x5f\x50\x86\xa8\xeb\x10\x64\x9c\xbf",
            b"\x27\x03custom-key\x01x",
            b"\x2f\x01\x25\xa8\x49\xe9\x5b\xa9\x7d\x7f\x00",
        ];
        let expected = [
            (":method", "GET"),
            (":status", "100"),
            ("user-agent", "no-cache"),
            ("custom-key", "x"),
            ("custom-key", ""),
        ];
        assert_eq!(decode(&bytes.concat()), fields(&expected));
    }

    #[test]
    fn there_and_back() {
        let long = "x".repeat(5000);
        let all: Vec<_> = STATIC
            .iter()
            .flat_map(|(name, value)| [(*name, *value), (*name, "y")])
            .collect();
        for part in all.chunks(10) {
            assert_eq!(decode(&encode(part)), fields(part));
        }
        let others = [
            ("a", ""),
            ("a-long-name-that-nobody-knows", &long),
            ("", ""),
        ];
        assert_eq!(decode(&encode(&others)), fields(&others));
    }

    #[test]
    fn fields_that_are_wrong() {
        for (bytes, error) in [
            (&b""[..], Error::Invalid),
            (b"\x00", Error::Invalid),
            // Of the dynamic table: the first number, and each kind of field.
            (b"\x02\x00\x80", Error::Dynamic),
            (b"\x00\x00\x80", Error::Dynamic),
            (b"\x00\x00\x40\x00", Error::Dynamic),
            (b"\x00\x00\x10", Error::Dynamic),
            (b"\x00\x00\x00\x00", Error::Dynamic),
            // Behind the last entry of the static table.
            (b"\x00\x00\xff\x24", Error::Invalid),
            // Too short, and a length that nobody can have.
            (b"\x00\x00\x51\x0b/index", Error::Invalid),
            (b"\x00\x00\x51", Error::Invalid),
            (b"\x00\x00\x51\x7f\xff\xff\xff\xff\xff\x01", Error::TooLong),
            // No Huffman code.
            (b"\x00\x00\x51\x81\x00", Error::Invalid),
        ] {
            assert_eq!(decode(bytes), Err(error), "{bytes:x?}");
        }
    }

    /// A few bytes can stand for many.
    #[test]
    fn too_many_headers() {
        let (name, value) = STATIC[63 + 22];
        let bytes = |count: usize| [&[0, 0][..], &[0xff, 22].repeat(count)].concat();
        let most = MAX_SECTION / (name.len() + value.len() + FIELD_OVERHEAD);
        assert_eq!(decode(&bytes(most)).unwrap().len(), most);
        assert_eq!(decode(&bytes(most + 1)), Err(Error::TooLong));
        let long = "x".repeat(MAX_SECTION);
        assert_eq!(decode(&encode(&[("a", &long)])), Err(Error::TooLong));
    }
}
