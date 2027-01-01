//! The variable-length integer of MoQT (8.1). It is not the one of QUIC.

use bytes::{BufMut, Bytes, BytesMut};

use crate::error::ParseError;

/// The leading one bits of the first byte say how many bytes follow it.
pub(crate) fn write_varint(buf: &mut BytesMut, value: u64) {
    let bits = 64 - value.leading_zeros() as usize;
    match bits.div_ceil(7).max(1) {
        len @ 1..=8 => {
            let ones = !(0xFFu8 >> (len - 1));
            let bytes = value.to_be_bytes();
            buf.put_u8(ones | bytes[8 - len]);
            buf.put_slice(&bytes[9 - len..]);
        }
        _ => {
            buf.put_u8(0xFF);
            buf.put_u64(value);
        }
    }
}

/// A length, and the bytes.
pub(crate) fn write_length_prefixed(buf: &mut BytesMut, bytes: &[u8]) {
    write_varint(buf, bytes.len() as u64);
    buf.put_slice(bytes);
}

/// Reads fields without taking them from the buffer, so that nothing has
/// changed if the last one turns out to be incomplete.
///
/// Bytes come out as copies of exactly their length. A slice of a few bytes would keep the whole
/// buffer alive, and nobody could tell from a `Bytes` how large that is.
#[derive(Debug)]
pub(crate) struct Cursor<'a> {
    data: &'a Bytes,
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(data: &'a Bytes) -> Self {
        Self { data, pos: 0 }
    }

    /// Bytes read so far.
    pub(crate) fn position(&self) -> usize {
        self.pos
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    pub(crate) fn u8(&mut self) -> Result<u8, ParseError> {
        let byte = *self.data.get(self.pos).ok_or(ParseError::Underflow)?;
        self.pos += 1;
        Ok(byte)
    }

    pub(crate) fn u16(&mut self) -> Result<u16, ParseError> {
        Ok(u16::from_be_bytes([self.u8()?, self.u8()?]))
    }

    pub(crate) fn varint(&mut self) -> Result<u64, ParseError> {
        let first = self.u8()?;
        let more = first.leading_ones() as usize;
        let rest = self
            .data
            .get(self.pos..self.pos + more)
            .ok_or(ParseError::Underflow)?;
        self.pos += more;
        // All of the first byte's bits are ones at 8, so nothing is left of it.
        let start = u64::from(first & 0x7Fu8.checked_shr(more as u32).unwrap_or(0));
        Ok(rest
            .iter()
            .fold(start, |value, byte| value << 8 | u64::from(*byte)))
    }

    /// To look at them here.
    pub(crate) fn slice(&mut self, len: u64) -> Result<&'a [u8], ParseError> {
        if len > self.remaining() as u64 {
            return Err(ParseError::Underflow);
        }
        let start = self.pos;
        self.pos += len as usize;
        Ok(&self.data[start..self.pos])
    }

    pub(crate) fn bytes(&mut self, len: u64) -> Result<Bytes, ParseError> {
        self.slice(len).map(Bytes::copy_from_slice)
    }

    /// This one keeps the buffer. Only for a buffer that stays anyway.
    pub(crate) fn shared(&mut self, len: u64) -> Result<Bytes, ParseError> {
        self.slice(len).map(|slice| self.data.slice_ref(slice))
    }

    pub(crate) fn length_prefixed(&mut self) -> Result<Bytes, ParseError> {
        let len = self.varint()?;
        self.bytes(len)
    }

    /// Everything up to the end.
    pub(crate) fn rest(&mut self) -> Bytes {
        let bytes = Bytes::copy_from_slice(&self.data[self.pos..]);
        self.pos = self.data.len();
        bytes
    }

    /// What was read since this position.
    pub(crate) fn bytes_since(&self, start: usize) -> Bytes {
        Bytes::copy_from_slice(&self.data[start..self.pos])
    }
}
