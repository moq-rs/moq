//! A reserved name of the project [`moq`](https://github.com/moq-rs/moq). There is nothing of use here
//! yet.
//!
//! For Media over QUIC in Rust, see [`moqt`](https://docs.rs/moqt) for applications,
//! [`moqr`](https://docs.rs/moqr) for relays, and [`moqp`](https://docs.rs/moqp) for the protocol.

pub fn add(left: u64, right: u64) -> u64 {
    left + right
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_works() {
        let result = add(2, 2);
        assert_eq!(result, 4);
    }
}
