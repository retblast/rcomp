//! Restart only the session shell. The launcher thread exits with RComp.
use rustix::process::Signal;
use std::{
	os::unix::process::ExitStatusExt,
	process::{Command, ExitStatus},
	time::{Duration, Instant},
};

fn intentional(status: ExitStatus) -> bool {
	// RShell sends TERM to the old instance during a --replace handoff.
	status.success()
		|| [Signal::TERM, Signal::INT, Signal::HUP]
			.iter()
			.any(|signal| status.signal() == Some(signal.as_raw()))
}

#[derive(Default)]
struct Backoff {
	failures: u32,
}

impl Backoff {
	fn next(&mut self, uptime: Duration) -> Option<Duration> {
		if uptime >= Duration::from_secs(60) {
			self.failures = 0;
		}
		if self.failures >= 3 {
			return None;
		}
		let delay = Duration::from_secs(1 << self.failures);
		self.failures += 1;
		Some(delay)
	}
}

pub(super) fn supervise(mut command: Command) {
	let mut backoff = Backoff::default();
	loop {
		let started = Instant::now();
		match command.status() {
			Ok(status) if intentional(status) => return,
			Ok(status) => eprintln!("Session shell exited with {status}"),
			Err(error) => {
				// A wait error does not prove that the child exited.
				eprintln!("Cannot run session shell: {error}");
				return;
			}
		}
		let Some(delay) = backoff.next(started.elapsed()) else {
			eprintln!("Session shell restart limit reached");
			return;
		};
		std::thread::sleep(delay);
	}
}

#[test]
fn test_recovery_backoff_bounds_and_resets_after_stable_run() {
	let mut backoff = Backoff::default();
	for delay in [1, 2, 4] {
		assert_eq!(
			backoff.next(Duration::ZERO),
			Some(Duration::from_secs(delay))
		);
	}
	assert_eq!(backoff.next(Duration::from_secs(59)), None);
	assert_eq!(
		backoff.next(Duration::from_secs(60)),
		Some(Duration::from_secs(1))
	);
}

#[test]
fn test_recovery_exit_distinguishes_replacement_from_crash() {
	for raw in [
		0,
		Signal::TERM.as_raw(),
		Signal::INT.as_raw(),
		Signal::HUP.as_raw(),
	] {
		assert!(intentional(ExitStatus::from_raw(raw)));
	}
	for raw in [1 << 8, Signal::KILL.as_raw(), Signal::ABORT.as_raw()] {
		assert!(!intentional(ExitStatus::from_raw(raw)));
	}
}
