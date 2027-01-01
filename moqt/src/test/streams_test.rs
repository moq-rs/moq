use bytes::Bytes;

use crate::transport::common::streams::{SMALL, join};

fn pieces(lengths: &[usize]) -> Vec<Bytes> {
    let piece = |(index, length): (usize, &usize)| vec![index as u8; *length].into();
    lengths.iter().enumerate().map(piece).collect()
}

fn lengths(pieces: &[Bytes]) -> Vec<usize> {
    pieces.iter().map(Bytes::len).collect()
}

/// A library that looks through all its pieces must not get thousands of them.
#[test]
fn small_pieces_are_joined() {
    let tiny = pieces(&[3, 1].repeat(500));
    let joined = join(tiny.clone());
    assert_eq!(lengths(&joined), [2000]);
    assert_eq!(joined.concat(), tiny.concat());

    let all = pieces(&[5, SMALL, 5, 7, SMALL - 1, 4000, SMALL, 9]);
    let joined = join(all.clone());
    assert_eq!(lengths(&joined), [5, SMALL, SMALL + 11, 4000, SMALL, 9]);
    assert_eq!(joined.concat(), all.concat());
    assert_eq!(join(Vec::new()), Vec::<Bytes>::new());
}

/// Neither are those that have no small neighbor.
#[test]
fn large_pieces_are_not_copied() {
    let all = pieces(&[5, 4000, 5, SMALL]);
    let joined = join(all.clone());
    let addresses = |pieces: &[Bytes]| pieces.iter().map(|it| it.as_ptr()).collect::<Vec<_>>();
    assert_eq!(addresses(&joined), addresses(&all));
}
