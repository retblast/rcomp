//! Single-output DRM backend. The caller supplies a dedicated seat device.
use crate::{Result, scanout::Scanout, server};
use drm::{
	buffer::{Buffer, DrmFourcc},
	control::{
		Device, Event, Mode, ModeTypeFlags, PageFlipFlags, connector, crtc, dumbbuffer::DumbBuffer,
		framebuffer,
	},
};
use rustix::event::{PollFd, PollFlags, poll};
use smithay::{
	backend::session::{Event as SessionEvent, Session, libseat::LibSeatSession},
	reexports::calloop::EventLoop,
};
use std::{
	os::fd::{AsFd, BorrowedFd, OwnedFd},
	path::Path,
	sync::Arc,
	time::Instant,
};

struct Card(OwnedFd);
impl AsFd for Card {
	fn as_fd(&self) -> BorrowedFd<'_> {
		self.0.as_fd()
	}
}
impl drm::Device for Card {}
impl Device for Card {}

struct Output {
	connector: connector::Handle,
	crtc: crtc::Handle,
	mode: Mode,
}

impl Card {
	fn output(&self) -> Result<Output> {
		let resources = self.resource_handles()?;
		for &handle in resources.connectors() {
			let info = self.get_connector(handle, true)?;
			if info.state() != connector::State::Connected {
				continue;
			}
			let Some(&mode) = info
				.modes()
				.iter()
				.find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
				.or_else(|| info.modes().first())
			else {
				continue;
			};
			for &encoder in info.encoders() {
				let mask = self.get_encoder(encoder)?.possible_crtcs();
				if let Some(&crtc) = resources.filter_crtcs(mask).first() {
					return Ok(Output {
						connector: handle,
						crtc,
						mode,
					});
				}
			}
		}
		Err("no connected display with a compatible CRTC".into())
	}

	fn buffer(&self, size: (u32, u32)) -> Result<(DumbBuffer, framebuffer::Handle)> {
		let buffer = self.create_dumb_buffer(size, DrmFourcc::Xrgb8888, 32)?;
		let fb = self.add_framebuffer(&buffer, 24, 32)?;
		Ok((buffer, fb))
	}
}

pub fn run(path: &Path, devices: &[std::ffi::OsString]) -> Result<()> {
	let (mut session, notifier) = LibSeatSession::new()?;
	let mut sessions = EventLoop::<Vec<SessionEvent>>::try_new()?;
	sessions
		.handle()
		.insert_source(notifier, |event, _, events| events.push(event))
		.map_err(|e| e.error)?;
	let mut changes = Vec::new();
	while !session.is_active() {
		sessions.dispatch(None, &mut changes)?;
		changes.clear();
	}
	let card = Card(session.open(path, rustix::fs::OFlags::RDWR)?);
	let mut active = true;
	let output = card.output()?;
	let (w, h) = output.mode.size();
	let size = (u32::from(w), u32::from(h));
	let mut input = crate::devices::open(devices, session.clone())?;
	let renderer = Scanout::new(size.0, size.1)?;
	let mut buffers = [card.buffer(size)?, card.buffer(size)?];
	let (mut display, mut app, listener) = server::init()?;
	app.set_mode(
		size.0,
		size.1,
		i32::try_from(output.mode.vrefresh())? * 1000,
	);
	let pitch = buffers[0].0.pitch() as usize;
	renderer.render(
		None,
		card.map_dumb_buffer(&mut buffers[0].0)?.as_mut(),
		pitch,
	)?;
	card.set_crtc(
		output.crtc,
		Some(buffers[0].1),
		(0, 0),
		&[output.connector],
		Some(output.mode),
	)?;
	eprintln!("KMS active {w}x{h} at {} Hz", output.mode.vrefresh());
	println!(
		"WAYLAND_DISPLAY={}",
		listener
			.socket_name()
			.ok_or("missing socket")?
			.to_string_lossy()
	);
	// Initial device notifications can already be queued before the first poll.
	crate::devices::dispatch(&mut input, &mut app, size, &mut session)?;
	let mut back = 1;
	let mut pending: Option<server::FrameCallbacks> = None;
	let start = Instant::now();
	let stats = std::env::var_os("RCOMP_FRAME_STATS").is_some();
	loop {
		let device_events = if active {
			PollFlags::IN
		} else {
			PollFlags::empty()
		};
		let mut fds = [
			PollFd::new(&card, device_events),
			PollFd::new(&listener, PollFlags::IN),
			PollFd::new(&display, PollFlags::IN),
			PollFd::new(&input, device_events),
			PollFd::new(&sessions, PollFlags::IN),
		];
		match poll(&mut fds, None) {
			Err(rustix::io::Errno::INTR) => continue,
			Err(e) => return Err(e.into()),
			Ok(_) => {}
		}
		let mut ready = fds.map(|fd| fd.revents());
		if ready[4].intersects(PollFlags::ERR | PollFlags::HUP) {
			return Err("seat connection lost".into());
		}
		if ready[4].contains(PollFlags::IN) {
			sessions.dispatch(std::time::Duration::ZERO, &mut changes)?;
			for change in changes.drain(..) {
				match change {
					SessionEvent::PauseSession if active => {
						active = false;
						input.suspend();
						crate::devices::dispatch(&mut input, &mut app, size, &mut session)?;
						eprintln!("session paused");
					}
					SessionEvent::ActivateSession if !active => {
						input.resume().map_err(|_| "input resume failed")?;
						crate::devices::dispatch(&mut input, &mut app, size, &mut session)?;
						card.set_crtc(
							output.crtc,
							Some(buffers[back ^ 1].1),
							(0, 0),
							&[output.connector],
							Some(output.mode),
						)?;
						if let Some(callbacks) = pending.take() {
							callbacks.complete(start.elapsed().as_millis() as u32);
							// The card was excluded from polling while paused. Consume
							// any old flip event before submitting the resume frame.
							let mut card_fd = [PollFd::new(&card, PollFlags::IN)];
							poll(&mut card_fd, Some(&rustix::event::Timespec::default()))?;
							ready[0] = card_fd[0].revents();
						}
						active = true;
						app.dirty = true;
						eprintln!("session resumed");
					}
					_ => {}
				}
			}
		}

		if ready[0].intersects(PollFlags::ERR | PollFlags::HUP) {
			return Err("DRM device lost".into());
		}
		if active && ready[0].contains(PollFlags::IN) {
			for event in card.receive_events()? {
				if let Event::PageFlip(flip) = event
					&& flip.crtc == output.crtc
					&& let Some(callbacks) = pending.take()
				{
					callbacks.complete(start.elapsed().as_millis() as u32);
					if stats {
						eprintln!("KMS flip complete sequence={}", flip.frame);
					}
				}
			}
		}
		while let Some(stream) = listener.accept()? {
			display
				.handle()
				.insert_client(stream, Arc::new(server::ClientState::default()))?;
		}
		let input_ready = ready[3].contains(PollFlags::IN);
		display.dispatch_clients(&mut app)?;
		if active && input_ready {
			crate::devices::dispatch(&mut input, &mut app, size, &mut session)?;
		}
		display.flush_clients()?;
		if active && app.dirty && pending.is_none() {
			let (buffer, fb) = &mut buffers[back];
			let pitch = buffer.pitch() as usize;
			renderer.render(
				app.frame.as_ref(),
				card.map_dumb_buffer(buffer)?.as_mut(),
				pitch,
			)?;
			card.page_flip(output.crtc, *fb, PageFlipFlags::EVENT, None)?;
			back ^= 1;
			pending = Some(app.take_callbacks());
			app.dirty = false;
		}
	}
}
