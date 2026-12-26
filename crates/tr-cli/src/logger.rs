//! Prints log messages the way the C++ version does.

use log::{LevelFilter, Log, Metadata, Record};

struct Logger;

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            let time = jiff::Zoned::now().strftime("%Y-%m-%dT%H:%M:%S%.3f%z");
            crate::err!("[{time}] {}: {}\n", record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

/// Only errors are shown until the program asks for more.
pub fn init() {
    if log::set_logger(&Logger).is_ok() {
        log::set_max_level(LevelFilter::Error);
    }
}
