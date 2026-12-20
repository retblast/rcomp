//! Convert host wheel units and preserve touchpad stops across frames.
use smithay::{
	backend::input::{Axis, AxisSource},
	input::pointer::AxisFrame,
};
use winit::event::{MouseScrollDelta, TouchPhase};

#[derive(Default)]
pub struct Scroll {
	active: [bool; 2],
}

impl Scroll {
	pub fn event(
		&mut self,
		delta: MouseScrollDelta,
		phase: TouchPhase,
		time: u32,
	) -> Option<AxisFrame> {
		// Winit reverses Wayland axis signs. The nested output uses physical
		// host pixels as its logical coordinate space.
		let (values, wheel) = match delta {
			MouseScrollDelta::LineDelta(x, y) => ([-f64::from(x), -f64::from(y)], true),
			MouseScrollDelta::PixelDelta(p) => ([-p.x, -p.y], false),
		};
		let mut frame = AxisFrame::new(time).source(if wheel {
			AxisSource::Wheel
		} else {
			AxisSource::Finger
		});
		let mut changed = false;
		for ((axis, value), active) in [Axis::Horizontal, Axis::Vertical]
			.into_iter()
			.zip(values)
			.zip(&mut self.active)
		{
			if value != 0.0 && value.is_finite() {
				if wheel {
					let units = (value * 120.0).round() as i32;
					if units != 0 {
						frame = frame.v120(axis, units);
					}
					frame = frame.value(axis, value * 15.0);
				} else {
					*active = true;
					frame = frame.value(axis, value);
				}
				changed = true;
			}
			if !wheel && *active && matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled) {
				frame = frame.stop(axis);
				*active = false;
				changed = true;
			}
		}
		changed.then_some(frame)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	type Result<T> = core::result::Result<T, Box<dyn std::error::Error>>;
	#[test]
	fn test_scroll_event_wheel_units() -> Result<()> {
		let frame = Scroll::default()
			.event(MouseScrollDelta::LineDelta(-0.5, 1.), TouchPhase::Moved, 42)
			.ok_or("missing wheel frame")?;
		assert_eq!(frame.axis, (7.5, -15.));
		assert_eq!(frame.v120, Some((60, -120)));
		assert_eq!(frame.source, Some(AxisSource::Wheel));
		assert_eq!(frame.time, 42);
		Ok(())
	}
	#[test]
	fn test_scroll_event_touchpad_stop() -> Result<()> {
		let mut scroll = Scroll::default();
		let pixels = |x, y| MouseScrollDelta::PixelDelta(winit::dpi::PhysicalPosition::new(x, y));
		let frame = scroll
			.event(pixels(0., 2.25), TouchPhase::Started, 1)
			.ok_or("missing start")?;
		assert_eq!(frame.axis, (0., -2.25));
		assert_eq!(frame.v120, None);
		let end = scroll
			.event(pixels(0., 0.), TouchPhase::Cancelled, 2)
			.ok_or("missing stop")?;
		assert_eq!(end.stop, (false, true));
		assert!(scroll.event(pixels(0., 0.), TouchPhase::Ended, 3).is_none());
		Ok(())
	}
}
