//! Runs the tests inside `moq_date_server`. With `test = true` for the example, Cargo
//! would do it, but then it does not build the program, which `date_test` needs.

#[allow(dead_code)]
#[path = "../examples/date/moq_date_server.rs"]
mod moq_date_server;
