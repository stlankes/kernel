//! Interface of the Sightglass benchmarks, which mark the measured section
//! by calling `bench.start` and `bench.end`.

use std::sync::Mutex;
use std::time::Instant;

static START: Mutex<Option<Instant>> = Mutex::new(None);

pub(crate) fn start() {
	*START.lock().unwrap() = Some(Instant::now());
}

pub(crate) fn end() {
	if let Some(start) = START.lock().unwrap().take() {
		eprintln!("bench: {} ns", start.elapsed().as_nanos());
	}
}
