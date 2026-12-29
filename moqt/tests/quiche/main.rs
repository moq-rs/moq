//! The tests of `simulation`, with the transport on `quiche`. It reads the clock itself, so
//! they run in real time, and have a little more of it.

#[path = "../simulation/handle_tests.rs"]
mod handle_tests;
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
mod simulation;

struct L(std::sync::Mutex<std::io::BufWriter<std::fs::File>>, std::time::Instant);
impl log::Log for L {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.target().starts_with("quiche::recovery") || m.target().starts_with("moqt")|| m.target() == "AU"
    }
    fn log(&self, r: &log::Record<'_>) {
        use std::io::Write;
        if self.enabled(r.metadata()) {
            let t = self.1.elapsed().as_micros();
            let _ = writeln!(self.0.lock().unwrap(), "{t} {} {}", r.target(), r.args());
        }
    }
    fn flush(&self) {
        use std::io::Write;
        let _ = self.0.lock().unwrap().flush();
    }
}
pub fn trace_on() {
    if let Ok(p) = std::env::var("TRACE_TO") {
        let f = std::io::BufWriter::new(std::fs::File::create(p).unwrap());
        let _ = log::set_boxed_logger(Box::new(L(std::sync::Mutex::new(f), std::time::Instant::now())));
        log::set_max_level(log::LevelFilter::Trace);
    }
}
