//! The tests of `simulation`, over WebTransport on `quinn`: the same sessions, the same
//! links, and the same simulated time.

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
#[path = "../simulation/quinn_tests.rs"]
mod quinn_tests;
#[allow(dead_code)]
#[path = "../simulation/runtime.rs"]
mod runtime;
#[path = "../simulation/runtime_tests.rs"]
mod runtime_tests;
#[path = "../simulation/session_tests.rs"]
mod session_tests;
#[path = "../simulation/simulation.rs"]
mod simulation;
#[path = "../simulation/stock.rs"]
mod stock;
mod web_tests;
