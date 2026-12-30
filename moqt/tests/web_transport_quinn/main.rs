//! WebTransport on `quinn`, in simulated time.

#[path = "../common/mod.rs"]
mod common;
mod kind;
#[path = "../common/web_transport/peer.rs"]
mod peer;
#[path = "../common/quinn/quinn_tests.rs"]
mod quinn_tests;
#[path = "../common/quinn/simulation.rs"]
mod simulation;
#[path = "../common/web_transport/web_tests.rs"]
mod web_tests;
