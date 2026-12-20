//! Input from explicitly selected event devices on a dedicated seat.
use crate::{Result, server::App};
use input::{
	Event, Libinput, LibinputInterface,
	event::{
		keyboard::{KeyState, KeyboardEvent, KeyboardEventTrait},
		pointer::{
			Axis as SourceAxis, ButtonState, PointerEvent, PointerEventTrait, PointerScrollEvent,
		},
	},
};
use rustix::fs::{Mode, OFlags, open as open_file};
use smithay::{
	backend::input::{Axis, AxisSource},
	input::pointer::AxisFrame,
};
use std::{ffi::OsString, os::fd::OwnedFd, path::Path};

struct Direct;
impl LibinputInterface for Direct {
	fn open_restricted(&mut self, path: &Path, flags: i32) -> std::result::Result<OwnedFd, i32> {
		let flags = OFlags::from_bits_retain(flags as u32) | OFlags::CLOEXEC;
		open_file(path, flags, Mode::empty()).map_err(|e| e.raw_os_error())
	}
	fn close_restricted(&mut self, fd: OwnedFd) {
		drop(fd);
	}
}
pub fn open(paths: &[OsString]) -> Result<Libinput> {
	let mut input = Libinput::new_from_path(Direct);
	for path in paths {
		let path = path.to_str().ok_or("invalid input device path")?;
		let mut device = input
			.path_add_device(path)
			.ok_or_else(|| format!("libinput could not open {path}"))?;
		if device.config_tap_finger_count() > 0 {
			device
				.config_tap_set_enabled(true)
				.map_err(|_| "cannot enable tap to click")?;
			if device.config_scroll_has_natural_scroll() {
				device
					.config_scroll_set_natural_scroll_enabled(true)
					.map_err(|_| "cannot enable natural scroll")?;
			}
		}
	}
	Ok(input)
}

fn scroll(
	event: &impl PointerScrollEvent,
	source: AxisSource,
	time: u32,
	units: impl Fn(SourceAxis) -> Option<i32>,
) -> AxisFrame {
	let mut frame = AxisFrame::new(time).source(source);
	for (raw, axis) in [
		(SourceAxis::Horizontal, Axis::Horizontal),
		(SourceAxis::Vertical, Axis::Vertical),
	] {
		if !event.has_axis(raw) {
			continue;
		}
		let value = event.scroll_value(raw);
		if value == 0.0 {
			frame = frame.stop(axis);
		} else {
			frame = frame.value(axis, value);
		}
		if let Some(v) = units(raw)
			&& v != 0
		{
			frame = frame.v120(axis, v);
		}
	}
	frame
}
fn clamp(x: f64, y: f64, size: (u32, u32)) -> (f64, f64) {
	(
		x.clamp(0., f64::from(size.0.saturating_sub(1))),
		y.clamp(0., f64::from(size.1.saturating_sub(1))),
	)
}
pub fn dispatch(input: &mut Libinput, app: &mut App, size: (u32, u32)) -> Result<()> {
	input.dispatch()?;
	for event in input {
		match event {
			Event::Keyboard(KeyboardEvent::Key(e)) => {
				app.key(e.key(), e.key_state() == KeyState::Pressed, e.time())
			}
			Event::Pointer(PointerEvent::Motion(e)) => {
				let (x, y) = app.pointer_position();
				app.pointer_motion(Some(clamp(x + e.dx(), y + e.dy(), size)), e.time());
			}
			Event::Pointer(PointerEvent::MotionAbsolute(e)) => app.pointer_motion(
				Some(clamp(
					e.absolute_x_transformed(size.0),
					e.absolute_y_transformed(size.1),
					size,
				)),
				e.time(),
			),
			Event::Pointer(PointerEvent::Button(e)) => app.pointer_button(
				e.button(),
				e.button_state() == ButtonState::Pressed,
				e.time(),
			),
			Event::Pointer(PointerEvent::ScrollWheel(e)) => {
				app.pointer_axis(scroll(&e, AxisSource::Wheel, e.time(), |a| {
					Some(e.scroll_value_v120(a).round() as i32)
				}))
			}
			Event::Pointer(PointerEvent::ScrollFinger(e)) => {
				app.pointer_axis(scroll(&e, AxisSource::Finger, e.time(), |_| None))
			}
			Event::Pointer(PointerEvent::ScrollContinuous(e)) => {
				app.pointer_axis(scroll(&e, AxisSource::Continuous, e.time(), |_| None))
			}
			_ => {}
		}
	}
	Ok(())
}

#[test]
fn test_devices_clamp_output_edges() {
	assert_eq!(clamp(-12., 900., (1280, 800)), (0., 799.));
	assert_eq!(clamp(1920., -1., (1920, 1200)), (1919., 0.));
	assert_eq!(clamp(0.25, 1.5, (800, 600)), (0.25, 1.5));
}
