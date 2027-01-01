//! The tests that all four transports have, each in a folder with the name of its feature:
//! whole connections between a client and a server, with TLS and a link that is slow and loses
//! packets. What they need of the transport is in `crate::simulation` and `crate::kind`.

mod draft_tests;
mod fetch_tests;
#[allow(clippy::single_range_in_vec_init)] // One range is not the numbers in it.
mod filter_tests;
mod handle_tests;
pub mod live;
mod mode_tests;
mod namespace_tests;
#[allow(dead_code)]
pub mod network;
pub mod priority_tests;
#[allow(dead_code)]
pub mod runtime;
mod runtime_tests;
mod session_tests;
mod stock;
