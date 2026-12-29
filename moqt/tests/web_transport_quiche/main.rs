//! The tests of `quiche`, over WebTransport. They run in real time as well.

#[path = "../simulation/fetch_tests.rs"]
mod fetch_tests;
#[path = "../simulation/handle_tests.rs"]
mod handle_tests;
mod kind;
#[path = "../simulation/live.rs"]
mod live;
#[allow(dead_code)]
#[path = "../simulation/network.rs"]
mod network;
#[path = "../simulation/priority_tests.rs"]
mod priority_tests;
#[path = "../simulation/runtime.rs"]
mod runtime;
#[path = "../simulation/runtime_tests.rs"]
mod runtime_tests;
#[path = "../simulation/session_tests.rs"]
mod session_tests;
#[path = "../quiche/simulation.rs"]
mod simulation;
#[path = "../simulation/stock.rs"]
mod stock;
