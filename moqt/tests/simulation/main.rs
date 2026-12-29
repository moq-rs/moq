//! Whole connections in simulated time: sessions, the QUIC transport on `quinn`,
//! TLS, and a link that is slow and loses packets.

mod handle_tests;
mod live;
mod network;
mod priority_tests;
mod quinn_tests;
#[allow(dead_code)]
mod runtime;
mod runtime_tests;
mod session_tests;
mod simulation;

pub fn trace_on() {}
