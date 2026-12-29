use bytes::{Buf, BufMut, Bytes, BytesMut};
use web_transport_proto::VarInt;

/// The largest part that is kept until it is complete.
const MAX_KEPT: u64 = 64 << 10;

/// Divides a stream into parts that each begin with a type and a length: the frames of
/// HTTP/3, and also its capsules. The stream comes in pieces of any size.
#[derive(Debug, Default)]
pub(super) struct Parts {
    /// The begin of a part, as far as it is here.
    buffer: BytesMut,
    /// `None`: between two parts, or in the type and the length of the next one.
    current: Option<Current>,
}

#[derive(Debug, Clone, Copy)]
struct Current {
    kind: u64,
    left: u64,
    treat: Treat,
}

/// What to do with a part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Treat {
    /// Wait until it is complete.
    Keep,
    /// Hand on what is in it, as it comes.
    Pass,
    Skip,
    /// It must not be there.
    Refuse,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Part {
    /// With its type and length in front.
    Whole { kind: u64, bytes: Bytes },
    /// What was in a part to pass on, or some of it.
    Piece(Bytes),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Broken {
    TooLong,
    Unexpected(u64),
}

/// The type and the length.
fn head(mut bytes: &[u8]) -> Option<(u64, u64)> {
    let kind = VarInt::decode(&mut bytes).ok()?;
    let length = VarInt::decode(&mut bytes).ok()?;
    Some((kind.into_inner(), length.into_inner()))
}

impl Parts {
    /// Takes from `data` until there is something to say. `None`: it has taken everything.
    pub(super) fn next(
        &mut self,
        data: &mut Bytes,
        treat: impl Fn(u64) -> Treat,
    ) -> Result<Option<Part>, Broken> {
        loop {
            let Some(current) = &mut self.current else {
                let Some((kind, left)) = head(&self.buffer) else {
                    if data.is_empty() {
                        return Ok(None);
                    }
                    self.buffer.put_u8(data.get_u8()); // 16 at most.
                    continue;
                };
                let treat = treat(kind);
                match treat {
                    Treat::Refuse => return Err(Broken::Unexpected(kind)),
                    Treat::Keep if left > MAX_KEPT => return Err(Broken::TooLong),
                    Treat::Keep => {}
                    Treat::Pass | Treat::Skip => self.buffer.clear(),
                }
                self.current = Some(Current { kind, left, treat });
                continue;
            };
            let length = usize::try_from(current.left).unwrap_or(usize::MAX);
            let piece = data.split_to(length.min(data.len()));
            current.left -= piece.len() as u64;
            let Current { kind, left, treat } = *current;
            if left == 0 {
                self.current = None;
            }
            if treat == Treat::Keep {
                self.buffer.extend_from_slice(&piece);
                if left == 0 {
                    let bytes = self.buffer.split().freeze();
                    return Ok(Some(Part::Whole { kind, bytes }));
                }
            } else if treat == Treat::Pass && !piece.is_empty() {
                return Ok(Some(Part::Piece(piece)));
            }
            if left > 0 {
                return Ok(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn treat(kind: u64) -> Treat {
        match kind {
            0 => Treat::Pass,
            1 => Treat::Keep,
            2 => Treat::Refuse,
            _ => Treat::Skip,
        }
    }

    /// All parts of a stream that comes in pieces of this size. What was passed on is put
    /// together again.
    fn parts(stream: &[u8], size: usize) -> Result<(Vec<Bytes>, Vec<u8>), Broken> {
        let mut parts = Parts::default();
        let (mut whole, mut passed) = (Vec::new(), Vec::new());
        for piece in stream.chunks(size) {
            let mut data = Bytes::copy_from_slice(piece);
            while let Some(part) = parts.next(&mut data, treat)? {
                match part {
                    Part::Whole { bytes, .. } => whole.push(bytes),
                    Part::Piece(piece) => passed.extend_from_slice(&piece),
                }
            }
            assert!(data.is_empty());
        }
        Ok((whole, passed))
    }

    #[test]
    fn pieces_of_any_size() {
        // The second one has a length in two bytes, the third one is empty.
        let mut stream = b"\x00\x02ab\x01\x40\x03xyz\x00\x00\x21\x04skip\x01\x00".to_vec();
        stream.extend_from_slice(b"\x40\x21\x00\x00\x01c\x01\x01");
        for size in 1..=stream.len() {
            let (whole, passed) = parts(&stream, size).unwrap();
            assert_eq!(whole, [&b"\x01\x40\x03xyz"[..], b"\x01\x00"]);
            assert_eq!(passed, b"abc");
        }
    }

    #[test]
    fn what_must_not_be_there() {
        assert_eq!(parts(b"\x21\x00\x02\x01", 1), Err(Broken::Unexpected(2)));
        // 65,537 bytes to keep. To skip any number of them costs nothing.
        assert_eq!(parts(b"\x01\x80\x01\x00\x01", 9), Err(Broken::TooLong));
        let long = b"\x21\xff\xff\xff\xff\xff\xff\xff\xffabc";
        assert_eq!(parts(long, 5), Ok((Vec::new(), Vec::new())));
    }
}
