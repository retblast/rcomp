//! Discover input devices on a seat or use an explicit list for tests.
use crate::{Result, server::App};
use input::{
	Event, Libinput, LibinputInterface,
	event::{
		DeviceEvent, EventTrait,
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
	if paths.is_empty() {
		let mut input = Libinput::new_with_udev(Direct);
		let seat = std::env::var("XDG_SEAT").unwrap_or_else(|_| "seat0".into());
		input
			.udev_assign_seat(&seat)
			.map_err(|_| format!("cannot monitor input on {seat}"))?;
		return Ok(input);
	}
	let mut input = Libinput::new_from_path(Direct);
	for path in paths {
		let path = path.to_str().ok_or("invalid input device path")?;
		input
			.path_add_device(path)
			.ok_or_else(|| format!("libinput could not open {path}"))?;
	}
	Ok(input)
}
fn configure(mut device: input::Device) -> Result<()> {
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
	Ok(())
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
// Multiple keyboards or mice can hold the same logical key or button.
// Only the first press and final release change the seat state.
fn seat_transition(pressed: bool, count: u32) -> bool {
	count == u32::from(pressed)
}

pub fn dispatch(input: &mut Libinput, app: &mut App, size: (u32, u32)) -> Result<()> {
	input.dispatch()?;
	for event in input {
		match event {
			Event::Device(DeviceEvent::Added(e)) => {
				if let Err(error) = configure(e.device()) {
					eprintln!("Input configuration failed: {error}")
				}
				if std::env::var_os("RCOMP_FRAME_STATS").is_some() {
					eprintln!("input added");
				}
			}
			Event::Device(DeviceEvent::Removed(_)) => {
				if std::env::var_os("RCOMP_FRAME_STATS").is_some() {
					eprintln!("input removed");
				}
			}
			Event::Keyboard(KeyboardEvent::Key(e)) => {
				let pressed = e.key_state() == KeyState::Pressed;
				if seat_transition(pressed, e.seat_key_count()) {
					app.key(e.key(), pressed, e.time());
				}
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
			Event::Pointer(PointerEvent::Button(e)) => {
				let pressed = e.button_state() == ButtonState::Pressed;
				if seat_transition(pressed, e.seat_button_count()) {
					app.pointer_button(e.button(), pressed, e.time());
				}
			}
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
fn test_devices_seat_transition_two_keyboards() {
	assert!(seat_transition(true, 1));
	assert!(!seat_transition(true, 2));
	assert!(!seat_transition(false, 1));
	assert!(seat_transition(false, 0));
}

#[test]
fn test_devices_clamp_output_edges() {
	assert_eq!(clamp(-12., 900., (1280, 800)), (0., 799.));
	assert_eq!(clamp(1920., -1., (1920, 1200)), (1919., 0.));
	assert_eq!(clamp(0.25, 1.5, (800, 600)), (0.25, 1.5));
}
