//! WebTransport on `quiche`, in real time as well.

#[path = "../common/mod.rs"]
mod common;
mod kind;
#[path = "../common/web_transport/peer.rs"]
mod peer;
#[path = "../common/quiche/simulation.rs"]
mod simulation;
#[path = "../common/web_transport/web_tests.rs"]
mod web_tests;
