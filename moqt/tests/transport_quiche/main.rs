//! Native QUIC on `quiche`. It reads the clock itself, so the tests run in real time, and have
//! a little more of it.

#[path = "../common/mod.rs"]
mod common;
mod kind;
#[path = "../common/quiche/simulation.rs"]
mod simulation;
