//! Random input. The peer can send anything: nothing may panic, and how the
//! bytes are cut may not matter.
//!
//! Every run does the same, from fixed seeds. To search longer, with a panic
//! on overflow as in a debug build:
//! `CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true MOQP_FUZZ_ROUNDS=20000000 cargo test --release -p moqp fuzz`
//! With another `MOQP_FUZZ_SEED`, the input is another one.

use bytes::{Bytes, BytesMut};

use super::hex;
use super::moq_codec_test::{decode, encode};
use super::moq_framer_test::vectors;
use crate::Version;
use crate::codec::{MoQControlCodec, ObjectStreamItem};
use crate::error::ParseError;
use crate::framer::*;
use crate::parameter::GroupOrder;
use crate::property::{Properties, TrackProperties, encode_properties};

/// xorshift64*
struct Random(u64);

impl Random {
    /// Each test has its own number.
    fn new(test: u64) -> Self {
        let first = std::env::var("MOQP_FUZZ_SEED").map_or(0, |seed| seed.parse::<u64>().unwrap());
        Self(first.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ test)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, limit: usize) -> usize {
        ((self.next() >> 32) as usize) % limit
    }

    fn pick<'a, T>(&mut self, list: &'a [T]) -> &'a T {
        &list[self.below(list.len())]
    }

    /// A changed copy of one of the seeds, or now and then noise.
    fn input(&mut self, seeds: &[Bytes]) -> Bytes {
        if self.below(16) == 0 {
            let len = self.below(40);
            return (0..len).map(|_| self.next() as u8).collect();
        }
        let mut data = self.pick(seeds).to_vec();
        for _ in 0..self.below(4) {
            let at = self.below(data.len() + 1);
            let byte = *self.pick(&[0, 1, 2, 3, 4, 0x7F, 0x80, 0x9D, 0xC0, 0xFE, 0xFF]);
            match self.below(6) {
                0 => data.insert(at, byte),
                1 => data.truncate(at),
                2 => {
                    // A piece of another seed.
                    let other = self.pick(seeds);
                    let from = self.below(other.len() + 1);
                    let to = from + self.below(other.len() - from + 1);
                    data.splice(at..at, other[from..to].iter().copied());
                }
                3 => {
                    // The largest integers, where sums overflow.
                    let last = 0xFF - self.below(3) as u8;
                    data.splice(at..at, [0xFF; 8].into_iter().chain([last]));
                }
                _ if at == data.len() => {}
                4 => data[at] = byte,
                _ => {
                    data.remove(at);
                }
            }
        }
        data.into()
    }

    /// The same bytes in pieces.
    fn cut(&mut self, mut data: Bytes) -> Vec<Bytes> {
        let mut parts = Vec::new();
        while !data.is_empty() {
            let len = 1 + self.below(data.len().min(9));
            parts.push(data.split_to(len));
        }
        parts
    }
}

fn rounds() -> usize {
    std::env::var("MOQP_FUZZ_ROUNDS").map_or(100_000, |rounds| rounds.parse().unwrap())
}

const REQUESTS: [FrameType; 7] = [
    FrameType::Subscribe,
    FrameType::Publish,
    FrameType::Fetch,
    FrameType::TrackStatus,
    FrameType::PublishNamespace,
    FrameType::SubscribeNamespace,
    FrameType::SubscribeTracks,
];

#[test]
fn fuzz_control_messages() {
    let mut random = Random::new(1);
    let mut parsed = 0;
    for &version in Version::ALL {
        let seeds = vectors(version);
        let bodies: Vec<_> = seeds.iter().map(|seed| seed.body.clone()).collect();
        for _ in 0..rounds() {
            let seed = random.pick(&seeds);
            let (mut context, mut frame_type) = (seed.context, seed.frame_type);
            if random.below(4) == 0 {
                context = StreamContext::Request {
                    request: *random.pick(&REQUESTS),
                    update: random.below(2) == 0,
                };
            }
            if random.below(4) == 0 {
                frame_type = random.pick(&seeds).frame_type;
            }
            let body = if random.below(2) == 0 {
                random.input(std::slice::from_ref(&seed.body))
            } else {
                random.input(&bodies)
            };
            let raw = RawFrame { frame_type, body };
            let frame = match parse_frame(version, context, &raw) {
                Ok(frame) => frame,
                Err(error) => {
                    assert_ne!(error, ParseError::Underflow, "{raw:?}");
                    continue;
                }
            };
            parsed += 1;
            // What was understood can be written, and means the same again.
            let text = format!("{frame:?}");
            let mut buf = BytesMut::new();
            match write_frame(&mut buf, version, context, frame.clone()) {
                // It may hold parameters that we accept but never send.
                Err(_) if matches!(frame, Frame::SubscribeTracks { .. }) => continue,
                result => assert_eq!(result, Ok(()), "{text}"),
            }
            // Replaced characters are longer, so a reason can be cut.
            if text.contains('\u{FFFD}') {
                continue;
            }
            let mut codec = MoQControlCodec::new();
            codec.push(buf.freeze());
            assert_eq!(codec.poll_frame(version, context), Ok(Some(frame)));
        }
    }
    // Otherwise the test shows little.
    assert!(parsed > rounds() / 5, "{parsed}");
}

#[test]
fn fuzz_control_streams() {
    let mut random = Random::new(2);
    for &version in Version::ALL {
        let mut seeds = Vec::new();
        for seed in vectors(version) {
            let mut buf = BytesMut::new();
            write_frame(&mut buf, version, seed.context, seed.frame).unwrap();
            seeds.push(buf.freeze());
        }
        for _ in 0..rounds() {
            let input = random.input(&seeds);
            let read = |parts: Vec<Bytes>| {
                let mut codec = MoQControlCodec::new();
                let mut frames = Vec::new();
                for part in parts {
                    codec.push(part);
                    while let Some(frame) = codec.poll_raw_frame().unwrap() {
                        frames.push(frame);
                    }
                }
                (frames, codec.buffered())
            };
            let whole = read(vec![input.clone()]);
            assert_eq!(read(random.cut(input)), whole);
        }
    }
}

#[test]
fn fuzz_object_streams() {
    let mut random = Random::new(3);
    let seeds = [
        "14 02 00 00 00  00 04 'abcd  00 04 'efgh",
        "7B 812C 07  05 02 3E 02 01 'x  03 00 00 03",
        "05 04  1F 0A 03 05 07 01 'a  01 01 'b  06 02 00  39 01 08 02 3E 02 01 'c",
        "05 04  1C 0A 05 07 00  4C 02 01 01 'd  01 01 'e  00 01 'f",
        "05 04  810C 01 04  13 06 07 00  808C 02 08  01 00  820C 04 04",
        "F0132B3E28 0000000000",
        "AF00 0000",
    ]
    .map(hex);
    let mut rewritten = 0;
    for &version in Version::ALL {
        for _ in 0..rounds() {
            let order = *random.pick(&[GroupOrder::OldestFirst, GroupOrder::NewestFirst]);
            let input = random.input(&seeds);
            let whole = decode(version, order, [input.clone()]);
            let parts = random.cut(input);
            assert_eq!(decode(version, order, parts), whole);
            let Ok(items) = whole else { continue };
            if !matches!(
                items[0],
                ObjectStreamItem::Header(StreamHeader::Subgroup(_) | StreamHeader::Fetch { .. })
            ) {
                continue;
            }
            // The writer is stricter, for example about the order of objects.
            if let Ok(bytes) = encode(version, order, &items) {
                rewritten += 1;
                assert_eq!(decode(version, order, [bytes]), Ok(items));
            }
        }
    }
    assert!(rewritten > rounds() / 5, "{rewritten}");
}

#[test]
fn fuzz_datagrams() {
    let mut random = Random::new(4);
    let seeds = [
        "0C 01 03 'ab",
        "03 01 03 09 07 02 3E 02 'ab",
        "28 01 03 09 04",
        "F0132B3E29 000000",
    ]
    .map(hex);
    for _ in 0..rounds() {
        match parse_datagram(&random.input(&seeds)) {
            Err(error) => assert_ne!(error, ParseError::Underflow),
            Ok(Datagram::Padding) => {}
            Ok(datagram) => {
                let Datagram::Object {
                    track_alias,
                    header,
                    last_in_group,
                    payload,
                } = &datagram
                else {
                    unreachable!()
                };
                let mut buf = BytesMut::new();
                write_datagram(&mut buf, *track_alias, header, *last_in_group, payload).unwrap();
                assert_eq!(parse_datagram(&buf.freeze()), Ok(datagram));
            }
        }
    }
}

#[test]
fn fuzz_properties() {
    let mut random = Random::new(5);
    let seeds = ["02 64 02 65 02 66 05 02 30 01 03 07 14 02", "0B 02 0B 00"].map(hex);
    for _ in 0..rounds() {
        let extensions = random.input(&seeds);
        let _ = TrackProperties::try_from(&extensions);
        let properties: Result<Vec<_>, _> = Properties::new(extensions).collect();
        if let Ok(properties) = properties {
            let encoded = encode_properties(properties.clone()).unwrap();
            let decoded: Result<Vec<_>, _> = Properties::new(encoded).collect();
            assert_eq!(decoded, Ok(properties));
        }
    }
}
