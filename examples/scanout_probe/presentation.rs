//! Check the clock, output and final event for each submitted buffer.
use super::State;
use std::time::Duration;
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::wp::presentation_time::client::{
	wp_presentation::{Event, WpPresentation},
	wp_presentation_feedback::{self as feedback, WpPresentationFeedback},
};

#[derive(Default)]
pub(super) struct Probe {
	clock: Option<u32>,
	outputs: usize,
	count: usize,
	last: Duration,
	pub discarded: bool,
}

impl Probe {
	pub fn check(&self, index: usize) {
		assert_eq!(self.clock, Some(rustix::time::ClockId::Monotonic as u32));
		assert_eq!(self.count, index + 1);
		assert_eq!(self.outputs, self.count);
		assert!(self.discarded);
	}
}

impl Dispatch<WpPresentation, ()> for State {
	fn event(
		state: &mut Self,
		_: &WpPresentation,
		event: Event,
		_: &(),
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		if let Event::ClockId { clk_id } = event {
			state.timing.clock = Some(clk_id);
		}
	}
}

impl Dispatch<WpPresentationFeedback, Option<usize>> for State {
	fn event(
		state: &mut Self,
		_: &WpPresentationFeedback,
		event: feedback::Event,
		index: &Option<usize>,
		_: &Connection,
		_: &QueueHandle<Self>,
	) {
		let probe = &mut state.timing;
		match event {
			feedback::Event::SyncOutput { .. } => probe.outputs += 1,
			feedback::Event::Discarded => {
				assert_eq!(*index, None);
				probe.discarded = true;
			}
			feedback::Event::Presented {
				tv_sec_hi,
				tv_sec_lo,
				tv_nsec,
				refresh,
				flags,
				..
			} => {
				assert_eq!(*index, Some(probe.count));
				assert!(tv_nsec < 1_000_000_000);
				let time =
					Duration::new(u64::from(tv_sec_hi) << 32 | u64::from(tv_sec_lo), tv_nsec);
				assert!(time > probe.last);
				probe.last = time;
				assert!(
					(1_000_000..=100_000_000).contains(&refresh),
					"refresh {refresh}"
				);
				let WEnum::Value(flags) = flags else {
					panic!("unknown presentation flags")
				};
				assert!(flags.contains(feedback::Kind::Vsync));
				assert_eq!(flags.contains(feedback::Kind::ZeroCopy), probe.count < 2);
				probe.count += 1;
			}
			_ => {}
		}
	}
}
