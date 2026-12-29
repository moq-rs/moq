//! Whole connections in simulated time: sessions, the adapter on `quinn-proto`, TLS
//! and a link that is slow and loses packets.

mod live;
mod network;
mod priority_tests;
mod runtime_tests;
mod session_tests;
mod simulation;
