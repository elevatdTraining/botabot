//! A process-wide logger for tests that captures every record, at every level, from every crate
//! (reqwest's own included), so a test can assert what was and wasn't logged.

use std::sync::{Mutex, OnceLock};

struct Capture(Mutex<Vec<String>>);

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        let line = format!("{} {} {}", record.level(), record.target(), record.args());
        self.0.lock().unwrap().push(line);
    }
    fn flush(&self) {}
}

static CAPTURE: OnceLock<&'static Capture> = OnceLock::new();

/// Installs the capturing logger (once per process) and returns everything logged so far.
/// Tests run in parallel, so filter the lines by something unique to the test.
pub fn lines() -> Vec<String> {
    let capture = CAPTURE.get_or_init(|| {
        let c: &'static Capture = Box::leak(Box::new(Capture(Mutex::new(Vec::new()))));
        let _ = log::set_logger(c);
        log::set_max_level(log::LevelFilter::Trace);
        c
    });
    capture.0.lock().unwrap().clone()
}

/// Call at the start of a test that later reads [`lines`].
pub fn install() {
    lines();
}
