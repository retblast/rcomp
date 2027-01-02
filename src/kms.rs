//! Multi-output DRM backend. Use the active seat’s primary GPU or an explicit card.
mod atomic;
mod capture;
pub(crate) mod cursor;
mod plane;
mod power;
mod presentation;
mod prime;
mod routes;
mod thread;
use crate::{
	Result,
	scale::{DisplayProfile, Scale},
	scanout::Scanout,
	server,
};
use drm::{
	ClientCapability,
	buffer::{Buffer, DrmFourcc},
	control::{
		Device, Mode, ModeTypeFlags, connector, crtc, dumbbuffer::DumbBuffer, framebuffer,
		plane as drm_plane,
	},
};
use rustix::event::{PollFd, PollFlags};
use smithay::{
	backend::session::{Event as SessionEvent, Session, libseat::LibSeatSession},
	reexports::calloop::EventLoop,
};
use std::{
	os::fd::{AsFd, BorrowedFd, OwnedFd},
	path::Path,
	time::{Duration, Instant},
};

struct Card(OwnedFd);
impl AsFd for Card {
	fn as_fd(&self) -> BorrowedFd<'_> {
		self.0.as_fd()
	}
}
impl drm::Device for Card {}
impl Device for Card {}

#[derive(PartialEq)]
struct Output {
	name: String,
	scale: Scale,
	connector: connector::Handle,
	crtc: crtc::Handle,
	mode: Mode,
	edid_caps: crate::color::EdidCapabilities,
	plane_caps: crate::color::KmsPlaneCaps,
}

impl Card {
	fn edid_and_profile(
		&self,
		info: &connector::Info,
	) -> Result<(DisplayProfile, crate::color::EdidCapabilities)> {
		let panel = info.interface() == connector::Interface::EmbeddedDisplayPort
			&& info.interface_id() == 1;
		let mut edid_bytes = Vec::new();
		for (&key, &value) in self.get_properties(info.handle())?.iter() {
			let prop = self.get_property(key)?;
			if prop.name().to_bytes() == b"EDID" && value != 0 {
				edid_bytes = self.get_property_blob(value).unwrap_or_default();
			}
		}
		let profile = DisplayProfile::detect(panel, &edid_bytes);
		let edid_caps = crate::color::EdidCapabilities::parse(&edid_bytes);
		Ok((profile, edid_caps))
	}
	fn scale(info: &connector::Info, profile: DisplayProfile) -> Result<Scale> {
		if let Ok(value) = std::env::var("RCOMP_SCALE_120") {
			let value = value
				.split(',')
				.nth(info.interface_id().saturating_sub(1) as usize)
				.unwrap_or_else(|| value.split(',').next().unwrap_or_default());
			let units = value.parse::<u32>()?;
			if !(120..=480).contains(&units) {
				return Err("RCOMP_SCALE_120 must be between 120 and 480".into());
			}
			return Ok(Scale(units));
		}
		Ok(profile.default_scale())
	}
	fn outputs(&self) -> Result<Vec<Output>> {
		let mut candidates = Vec::new();
		let resources = self.resource_handles()?;
		for &handle in resources.connectors() {
			let info = self.get_connector(handle, true)?;
			if info.state() != connector::State::Connected {
				continue;
			}
			let preferred = info
				.modes()
				.iter()
				.find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
				.or_else(|| info.modes().first());
			let Some(pref) = preferred else {
				continue;
			};
			let pref_size = pref.size();
			let Some(&mode) = info
				.modes()
				.iter()
				.filter(|m| m.size() == pref_size)
				.max_by_key(|m| (m.vrefresh(), m.clock()))
			else {
				continue;
			};
			if mode != *pref {
				eprintln!(
					"KMS {} selected {}x{} at {} Hz (preferred was {} Hz)",
					info,
					mode.size().0,
					mode.size().1,
					mode.vrefresh(),
					pref.vrefresh()
				);
			}
			let mut choices = Vec::new();
			for &encoder in info.encoders() {
				let mask = self.get_encoder(encoder)?.possible_crtcs();
				for crtc in resources.filter_crtcs(mask) {
					if !choices.contains(&crtc) {
						choices.push(crtc);
					}
				}
			}
			let (profile, edid_caps) = self.edid_and_profile(&info)?;
			let scale = Self::scale(&info, profile)?;
			candidates.push((
				info.to_string(),
				scale,
				handle,
				mode,
				choices,
				profile,
				edid_caps,
			));
		}
		candidates.sort_by_key(|(name, _, _, _, _, profile, _)| {
			(
				*profile != DisplayProfile::CrtHdmi,
				name.starts_with("eDP-"),
			)
		});
		let choices = candidates
			.iter_mut()
			.map(|c| std::mem::take(&mut c.4))
			.collect::<Vec<_>>();
		Ok(candidates
			.into_iter()
			.zip(routes::assign(&choices))
			.filter_map(|((name, scale, connector, mode, _, _, edid_caps), crtc)| {
				let crtc = crtc?;
				let plane_caps = atomic::probe_plane_caps(self, connector, Some(crtc));
				Some(Output {
					name,
					scale,
					connector,
					mode,
					crtc,
					edid_caps,
					plane_caps,
				})
			})
			.collect())
	}
	fn buffer(&self, size: (u32, u32)) -> Result<(DumbBuffer, framebuffer::Handle)> {
		let buffer = self.create_dumb_buffer(size, DrmFourcc::Xrgb8888, 32)?;
		let fb = self.add_framebuffer(&buffer, 24, 32)?;
		Ok((buffer, fb))
	}
}

struct PendingFlip {
	seq: u64,
	feedback: presentation::Feedback,
	scene_changed: bool,
	cursor_changed: bool,
	callbacks: server::FrameCallbacks,
	lock_epoch: Option<u64>,
	started: Instant,
}

const BUFFER_COUNT: usize = 3;
// A missing page flip event must not freeze the head forever.
const FLIP_TIMEOUT: Duration = Duration::from_secs(2);
// Bound client accepts per loop iteration so a connection flood cannot starve KMS.
const ACCEPT_BATCH: usize = 16;

fn flip_stalled(started: Instant, now: Instant) -> bool {
	now.saturating_duration_since(started) >= FLIP_TIMEOUT
}

struct DisplayHead {
	generation: u64,
	sequence: presentation::Sequence,
	refresh: smithay::wayland::presentation::Refresh,
	capture: capture::Revisions,
	asleep: bool,
	power_failed: bool,
	cursor: cursor::Cursor,
	has_hw_cursor: bool,
	next_flip_seq: u64,
	pending: Option<PendingFlip>,
	queued: Option<PendingFlip>,
	direct: prime::DirectBuffers,
	output: Output,
	color_props: atomic::ColorProps,
	renderer: Scanout,
	buffers: [(DumbBuffer, framebuffer::Handle); BUFFER_COUNT],
	targets: [Option<wgpu::Texture>; BUFFER_COUNT],
	back: usize,
}

impl DisplayHead {
	#[expect(
		clippy::too_many_arguments,
		reason = "DisplayHead::enable wires per-output resources, commit thread handle, and generation"
	)]
	fn enable(
		card: &Card,
		commit: &thread::CommitHandle,
		resources: &drm::control::ResourceHandles,
		claimed: &mut std::collections::HashSet<drm_plane::Handle>,
		generation: u64,
		output: Output,
		app: &mut crate::outputs::Scene,
		locked: bool,
	) -> Result<Self> {
		let atomic = card.atomic_output(resources, output.crtc, output.connector, claimed)?;
		let has_hw_cursor = atomic.has_cursor_plane();
		commit.register_output(output.crtc, generation, atomic)?;
		let (w, h) = output.mode.size();
		let size = (u32::from(w), u32::from(h));
		app.scale = output.scale;
		app.color.edid = output.edid_caps.clone();
		app.color.plane_caps = output.plane_caps;
		if let Ok(store) =
			crate::color::ColorConfigStore::load(&crate::color::ColorConfigStore::default_path())
			&& let Some(mut cfg) = store.monitors.get(&output.name).cloned()
		{
			for warning in cfg.validate_and_clamp() {
				eprintln!("Color config {}: {warning}", output.name);
			}
			app.color.apply_config(cfg);
		}
		let clock_mhz = f64::from(output.mode.clock()) / 1000.0;
		let encoding = if output.name.starts_with("DP-") || output.name.starts_with("eDP-") {
			crate::color::WireEncoding::Dp8b10b
		} else {
			crate::color::WireEncoding::HdmiTmds
		};
		let requested_bpc = if app.color.output.mode.is_hdr() {
			crate::color::WireBpc::Bpc10
		} else {
			crate::color::WireBpc::Bpc8
		};
		app.color.replan(clock_mhz, encoding, requested_bpc, 8);
		let mut renderer = Scanout::new(size.0, size.1)?;
		renderer.set_color_state(
			crate::color::SourceColorState::srgb_default(),
			app.color.output,
			app.color.plan.wire_bpc.bits(),
			app.color.plan.dither_mode,
		);
		let mut color_props = atomic::ColorProps::new(card, output.connector);
		let mut backend =
			atomic::DrmColorBackend::with_props(card, commit, output.connector, &mut color_props);
		if let Err(err) = app
			.color
			.commit_kms_state(output.name.clone(), 0x3432_5258, &mut backend)
		{
			eprintln!("KMS initial color commit on {}: {err}", output.name);
		}
		let mut buffers = [card.buffer(size)?, card.buffer(size)?, card.buffer(size)?];
		let targets = std::array::from_fn(|i| {
			card.buffer_to_prime_fd(buffers[i].0.handle(), drm::RDWR | drm::CLOEXEC)
				.ok()
				.and_then(|fd| {
					renderer
						.import_scanout_target(fd, size.0, size.1, u64::from(buffers[i].0.pitch()))
						.ok()
				})
		});
		if targets.iter().all(Option::is_some) {
			eprintln!(
				"KMS zero-readback triple-buffered scanout enabled for {}",
				output.name
			);
		} else {
			eprintln!(
				"KMS zero-readback scanout unavailable for {}, using dumb-buffer readback",
				output.name
			);
		}
		let pitch = buffers[0].0.pitch() as usize;
		let initial = app
			.frame
			.as_ref()
			.filter(|_| !locked && app.tiles.is_empty());
		renderer.render(
			initial,
			initial.and_then(|(w, h, _)| app.blit(*w, *h)),
			card.map_dumb_buffer(&mut buffers[0].0)?.as_mut(),
			pitch,
			None,
			true,
		)?;
		let mut head = Self {
			generation,
			sequence: Default::default(),
			refresh: presentation::refresh(output.mode),
			capture: Default::default(),
			asleep: false,
			power_failed: false,
			cursor: cursor::Cursor::new(),
			has_hw_cursor,
			next_flip_seq: 1,
			pending: None,
			queued: None,
			direct: prime::DirectBuffers::default(),
			output,
			color_props,
			renderer,
			buffers,
			targets,
			back: 1,
		};
		head.restore(commit)?;
		app.invalidate();
		eprintln!("KMS active {w}x{h} at {} Hz", head.output.mode.vrefresh());
		Ok(head)
	}

	fn restore(&mut self, commit: &thread::CommitHandle) -> Result<()> {
		let (w, h) = self.output.mode.size();
		let fb = self
			.direct
			.active_fb()
			.unwrap_or(self.buffers[(self.back + BUFFER_COUNT - 1) % BUFFER_COUNT].1);
		let rect = plane::PlaneRect::full(fb, (u32::from(w), u32::from(h)));
		commit.enable_output(self.output.crtc, self.output.mode, rect)?;
		Ok(())
	}

	fn disable(mut self, card: &Card, commit: &thread::CommitHandle) -> Result<()> {
		self.queued = None;
		commit.clear_cursor(self.output.crtc);
		commit.disable_output(self.output.crtc)?;
		self.cursor.disable(card)?;
		self.color_props.destroy_previous_blob(card);
		self.direct.clear_all(card)?;
		for (buffer, fb) in self.buffers {
			card.destroy_framebuffer(fb)?;
			card.destroy_dumb_buffer(buffer)?;
		}
		Ok(())
	}
}

fn enable(
	card: &Card,
	commit: &thread::CommitHandle,
	next_generation: &mut u64,
	outputs: Vec<Output>,
	app: &mut server::App,
) -> Result<Vec<DisplayHead>> {
	let mut modes = Vec::new();
	for output in &outputs {
		let (w, h) = output.mode.size();
		modes.push((
			output.name.clone(),
			smithay::output::Mode {
				size: (i32::from(w), i32::from(h)).into(),
				refresh: i32::try_from(output.mode.vrefresh())? * 1000,
			},
			output.scale,
		));
	}
	app.arrange(modes);
	if outputs.is_empty() {
		eprintln!("KMS waiting for display");
	}
	let locked = app.is_locked();
	let resources = card.resource_handles()?;
	let mut claimed = std::collections::HashSet::new();
	let mut heads = Vec::with_capacity(outputs.len());
	for (output, scene) in outputs.into_iter().zip(&mut app.scenes) {
		let generation = *next_generation;
		*next_generation = next_generation.wrapping_add(1);
		if *next_generation == 0 {
			*next_generation = 1;
		}
		match DisplayHead::enable(
			card,
			commit,
			&resources,
			&mut claimed,
			generation,
			output,
			scene,
			locked,
		) {
			Ok(head) => heads.push(head),
			Err(err) => {
				for head in heads {
					let name = head.output.name.clone();
					if let Err(disable_err) = head.disable(card, commit) {
						eprintln!("KMS failed to unwind head {name}: {disable_err}");
					}
				}
				return Err(err);
			}
		}
	}
	Ok(heads)
}

pub fn run(path: &Path, devices: &[std::ffi::OsString], mut start_shell: bool) -> Result<()> {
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
	let selected;
	let path = if path == Path::new("auto") {
		let seat = session.seat();
		selected = smithay::backend::udev::primary_gpu(&seat)?
			.ok_or_else(|| format!("no DRM card available on {seat}"))?;
		eprintln!("KMS selected {} on {seat}", selected.display());
		selected.as_path()
	} else {
		path
	};
	let card = Card(session.open(path, rustix::fs::OFlags::RDWR)?);
	drm::Device::set_client_capability(&card, ClientCapability::Atomic, true)
		.map_err(|err| format!("DRM atomic modesetting is required: {err}"))?;
	// Expose cursor planes on virtualized KMS drivers (virtio_gpu, qxl, vmwgfx).
	let _ = drm::Device::set_client_capability(&card, ClientCapability::CursorPlaneHotspot, true);
	let commit = thread::CommitHandle::spawn(&card)?;
	let mut active = true;
	let dpms = power::delay()?;
	let monitor = udev::MonitorBuilder::new()?
		.match_subsystem("drm")?
		.listen()?;
	let mut input = crate::devices::open(devices, session.clone())?;
	let (mut display, mut app, listener) = server::init(true)?;
	let monotonic =
		drm::Device::get_driver_capability(&card, drm::DriverCapability::MonotonicTimestamp)
			.unwrap_or(0)
			!= 0;
	smithay::wayland::presentation::PresentationState::new::<server::App>(
		&app.dh,
		rustix::time::ClockId::Monotonic as u32,
	);
	let mut feed = crate::ipc::Feed::bind(listener.socket_name().ok_or("missing socket")?)?;
	let effects = std::sync::Arc::new(std::sync::atomic::AtomicU8::default());
	let mut preferences = crate::preferences::start(app.reduced_motion.clone(), effects.clone());
	let mut xwayland = if std::env::var_os("RCOMP_NO_XWAYLAND").is_some_and(|v| v == "1") {
		None
	} else {
		let dh = app.dh.clone();
		match crate::xwayland::Runtime::start(&dh, &mut app) {
			Ok(rt) => Some(rt),
			Err(error) => {
				eprintln!("XWayland unavailable: {error}");
				None
			}
		}
	};
	smithay::wayland::fractional_scale::FractionalScaleManagerState::new::<server::App>(&app.dh);
	smithay::wayland::viewporter::ViewporterState::new::<server::App>(&app.dh);
	crate::material::init(&app.dh);
	crate::screencopy::Screencopy::init(&app.dh, true);
	// Report the device actually opened by the seat, including explicit card paths.
	let dmabuf_device = rustix::fs::fstat(&card)?.st_rdev;
	let feedback = smithay::wayland::dmabuf::DmabufFeedbackBuilder::new(
		dmabuf_device,
		crate::direct::LINEAR_FORMATS,
	)
	.build()?;
	app.image_capture.set_dmabuf_device(dmabuf_device);
	app.dmabuf
		.create_global_with_default_feedback::<server::App>(&app.dh, &feedback);
	let mut next_generation: u64 = 1;
	let mut heads = enable(
		&card,
		&commit,
		&mut next_generation,
		card.outputs()?,
		&mut app,
	)?;
	let mut size = app.output_size();
	println!(
		"WAYLAND_DISPLAY={}",
		listener
			.socket_name()
			.ok_or("missing socket")?
			.to_string_lossy()
	);
	// Initial device notifications can already be queued before the first poll.
	crate::devices::dispatch(&mut input, &mut app, size, &mut session)?;

	let start = Instant::now();
	let stats = std::env::var_os("RCOMP_FRAME_STATS").is_some_and(|v| v != "0" && !v.is_empty());
	let mut previous_slide = 0.;
	let mut animation = crate::pointer_image::Animation::default();
	loop {
		let x11_ready = app.shortcuts.x11_display().is_some();
		let x11_failed = xwayland.is_none()
			|| (!app.xwayland.wm_ready() && start.elapsed() > Duration::from_secs(2));
		if start_shell && active && !heads.is_empty() && (x11_ready || x11_failed) {
			app.start_rshell();
			start_shell = false;
		}
		let device_events = if active {
			PollFlags::IN
		} else {
			PollFlags::empty()
		};
		let wake_fd = commit.wake_fd();
		let fds = [
			PollFd::new(&wake_fd, device_events),
			PollFd::new(&listener, PollFlags::IN),
			PollFd::new(&display, PollFlags::IN),
			PollFd::new(&input, device_events),
			PollFd::new(&sessions, PollFlags::IN),
			PollFd::new(&monitor, PollFlags::IN),
			preferences.as_ref().map_or_else(
				|| PollFd::new(&listener, PollFlags::empty()),
				|stream| PollFd::new(stream, PollFlags::IN),
			),
			xwayland.as_ref().map_or_else(
				|| PollFd::new(&listener, PollFlags::empty()),
				|rt| PollFd::new(rt, PollFlags::IN),
			),
		];
		let awake = active
			&& heads
				.iter()
				.zip(&app.scenes)
				.any(|(h, scene)| !h.asleep && scene.enabled);
		let animation_wait = if awake { animation.timeout() } else { None };
		let now = Instant::now();
		let power_wait = if active
			&& matches!(app.lock.phase, crate::lock::Phase::Locked)
			&& heads.iter().zip(&app.scenes).any(|(h, scene)| {
				scene.enabled && !h.asleep && !h.power_failed && h.pending.is_none()
			}) {
			app.idle.power_wait(now, dpms)
		} else {
			None
		};
		let x11_wait = if start_shell && !x11_ready && !x11_failed {
			Some(Duration::from_secs(2).saturating_sub(start.elapsed()))
		} else {
			None
		};
		let idle_wait = app
			.idle
			.timeout(now)
			.into_iter()
			.chain(power_wait)
			.chain(x11_wait)
			.min()
			.map(|wait| rustix::event::Timespec {
				tv_sec: wait.as_secs() as i64,
				tv_nsec: wait.subsec_nanos().into(),
			});
		let timeout = [animation_wait, idle_wait]
			.into_iter()
			.flatten()
			.min_by_key(|t| (t.tv_sec, t.tv_nsec));
		let (ready, incoming) = match feed.wait(&fds, timeout.as_ref()) {
			Err(rustix::io::Errno::INTR) => continue,
			Err(e) => return Err(e.into()),
			Ok(incoming) => incoming,
		};
		if !ready[6].is_empty()
			&& let Some(stream) = preferences.as_mut()
		{
			use std::io::Read;
			if !matches!(stream.read(&mut [0; 256]), Ok(n) if n > 0) {
				preferences = None;
			}
			for scene in &mut app.scenes {
				if scene.has_panels() || scene.has_window_popups() {
					scene.invalidate();
				}
			}
		}
		if ready[4].intersects(PollFlags::ERR | PollFlags::HUP) {
			return Err("seat connection lost".into());
		}
		let mut resumed = false;
		if ready[4].contains(PollFlags::IN) {
			sessions.dispatch(std::time::Duration::ZERO, &mut changes)?;
			for change in changes.drain(..) {
				match change {
					SessionEvent::PauseSession if active => {
						active = false;
						commit.set_active(false)?;
						app.cancel_drag();
						app.swipe.cancel();
						input.suspend();
						crate::devices::dispatch(&mut input, &mut app, size, &mut session)?;
						eprintln!("session paused");
					}
					SessionEvent::ActivateSession if !active => {
						input.resume().map_err(|_| "input resume failed")?;
						crate::devices::dispatch(&mut input, &mut app, size, &mut session)?;
						resumed = true;
						active = true;
						for scene in &mut app.scenes {
							scene.invalidate();
						}
						eprintln!("session resumed");
					}
					_ => {}
				}
			}
		}

		if ready[5].intersects(PollFlags::ERR | PollFlags::HUP) {
			return Err("DRM monitor lost".into());
		}
		let mut changed = false;
		if ready[5].contains(PollFlags::IN) {
			for event in monitor.iter() {
				changed |= event.event_type() == udev::EventType::Change;
			}
		}
		if active && (changed || resumed) {
			let next = card.outputs()?;
			let replace = heads.iter().map(|h| &h.output).ne(next.iter());
			if replace || resumed {
				for (index, head) in heads.iter_mut().enumerate() {
					if !replace {
						commit.reset_output(head.output.crtc)?;
						if app.scenes[index].enabled {
							head.restore(&commit)?;
						}
						head.asleep = !app.scenes[index].enabled;
						head.power_failed = false;
						head.cursor.invalidate();
					}
					if let Some(flip_data) = head.pending.take() {
						flip_data
							.callbacks
							.complete(start.elapsed().as_millis() as u32);
					}
					if let Some(flip_data) = head.queued.take() {
						flip_data
							.callbacks
							.complete(start.elapsed().as_millis() as u32);
					}
				}
				if replace {
					for head in heads.drain(..) {
						head.disable(&card, &commit)?;
					}
					heads = enable(&card, &commit, &mut next_generation, next, &mut app)?;
					size = app.output_size();
					feed.mark_dirty();
				}
			}
			if resumed {
				commit.set_active(true)?;
			}
		}
		if ready[0].intersects(PollFlags::ERR | PollFlags::HUP) {
			for event in commit.drain_events() {
				if let thread::KmsEvent::DeviceLost(msg) = event {
					return Err(msg.into());
				}
			}
			return Err("DRM device lost".into());
		}
		if active && ready[0].contains(PollFlags::IN) {
			for event in commit.drain_events() {
				match event {
					thread::KmsEvent::DeviceLost(msg) => return Err(msg.into()),
					thread::KmsEvent::Flipped {
						crtc,
						generation,
						seq,
						cursor_seq,
						frame,
						duration,
					} => {
						if let Some((index, head)) = heads
							.iter_mut()
							.enumerate()
							.find(|(_, h)| h.output.crtc == crtc && h.generation == generation)
						{
							head.direct.on_flip_complete(&card, seq)?;
							if let Some(cs) = cursor_seq
								&& head.cursor.mark_committed(cs)
							{
								head.capture.pointer_moved();
							}
							let matched_flip =
								match (head.pending.as_ref(), head.queued.as_ref(), seq) {
									(Some(p), _, Some(s)) if p.seq == s => head.pending.take(),
									(_, Some(q), Some(s)) if q.seq == s => {
										if let Some(stale) = head.pending.take() {
											stale
												.callbacks
												.complete(start.elapsed().as_millis() as u32);
										}
										head.queued.take()
									}
									_ => None,
								};
							if let Some(flip_data) = matched_flip {
								head.capture.presented(&flip_data);
								flip_data.feedback.complete(
									&app.scenes[index],
									monotonic.then_some(duration),
									head.sequence.advance(frame),
									head.refresh,
									head.direct.has_on_screen(),
								);
								flip_data
									.callbacks
									.complete(start.elapsed().as_millis() as u32);
								app.lock.mark_presented(index, flip_data.lock_epoch);
								app.lock.confirm_if_ready();
								let tones = head.renderer.drain_tone_samples();
								if !tones.is_empty() {
									app.light.publish_tones(tones, Instant::now());
								}
								let (ink_hints, ink_coverage) = head.renderer.drain_ink_hints();
								if !ink_hints.is_empty() {
									app.light.publish_ink_hints(ink_hints);
								}
								if !ink_coverage.is_empty() {
									app.light.publish_ink_coverage(ink_coverage);
								}
								if stats {
									eprintln!("KMS flip complete sequence={frame}");
								}
								if let Some(mut next) = head.queued.take() {
									next.started = Instant::now();
									head.pending = Some(next);
									if stats {
										eprintln!("KMS triple-buffer flip promoted");
									}
								}
							}
						}
					}
					thread::KmsEvent::CursorCommitted {
						crtc,
						generation,
						cursor_seq,
					} => {
						if let Some(head) = heads
							.iter_mut()
							.find(|h| h.output.crtc == crtc && h.generation == generation)
							&& head.cursor.mark_committed(cursor_seq)
						{
							head.capture.pointer_moved();
						}
					}
					thread::KmsEvent::CursorFailed {
						crtc,
						generation,
						cursor_seq,
						error,
					} => {
						if let Some((index, head)) = heads
							.iter_mut()
							.enumerate()
							.find(|(_, h)| h.output.crtc == crtc && h.generation == generation)
						{
							head.cursor
								.mark_failed(&card, &head.output.name, cursor_seq, &error);
							app.scenes[index].invalidate();
						}
					}
					thread::KmsEvent::PrimaryFailed {
						crtc,
						generation,
						seq,
						error,
					} => {
						if let Some((index, head)) = heads
							.iter_mut()
							.enumerate()
							.find(|(_, h)| h.output.crtc == crtc && h.generation == generation)
						{
							eprintln!("KMS primary flip failed on {}: {error}", head.output.name);
							head.direct.on_primary_failed(&card, seq)?;
							if head.pending.as_ref().is_some_and(|p| p.seq == seq) {
								if let Some(flip_data) = head.pending.take() {
									flip_data
										.callbacks
										.complete(start.elapsed().as_millis() as u32);
								}
								if let Some(mut next) = head.queued.take() {
									next.started = Instant::now();
									head.pending = Some(next);
								}
							} else if head.queued.as_ref().is_some_and(|q| q.seq == seq)
								&& let Some(flip_data) = head.queued.take()
							{
								flip_data
									.callbacks
									.complete(start.elapsed().as_millis() as u32);
							}
							app.scenes[index].invalidate();
						}
					}
				}
			}
		}
		if active {
			let now = Instant::now();
			for (index, head) in heads.iter_mut().enumerate() {
				if !head
					.pending
					.as_ref()
					.is_some_and(|flip| flip_stalled(flip.started, now))
				{
					continue;
				}
				let Some(flip_data) = head.pending.take() else {
					continue;
				};
				if let Some(dropped) = head.queued.take() {
					dropped
						.callbacks
						.complete(start.elapsed().as_millis() as u32);
				}
				commit.clear_in_flight(head.output.crtc);
				eprintln!(
					"KMS page flip stalled on {} after {} ms; releasing pending state",
					head.output.name,
					now.saturating_duration_since(flip_data.started).as_millis()
				);
				flip_data
					.callbacks
					.complete(start.elapsed().as_millis() as u32);
				app.scenes[index].invalidate();
				app.lock.confirm_if_ready();
			}
		}
		for _ in 0..ACCEPT_BATCH {
			let Some(stream) = listener.accept()? else {
				break;
			};
			app.connect_client(stream)?;
		}
		let input_ready = ready[3].contains(PollFlags::IN);
		if display.dispatch_clients(&mut app)? > 0 {
			app.prune_window_children(None);
		}
		if ready[7].contains(PollFlags::IN)
			&& let Some(rt) = xwayland.as_mut()
		{
			if let Err(error) = rt.dispatch(&mut app) {
				eprintln!("XWayland dispatch failed: {error}");
				app.teardown_xwayland();
				xwayland = None;
			} else {
				feed.mark_dirty();
			}
		}
		crate::color::protocol::flush_pending_info(&mut app.pending_color_info);
		if ready[2].contains(PollFlags::IN) {
			feed.mark_dirty();
		}
		if active && input_ready {
			crate::devices::dispatch(&mut input, &mut app, size, &mut session)?;
			feed.mark_dirty();
		}
		let now = Instant::now();
		app.tick_idle(now, active);
		if active {
			let idle_sleep = matches!(app.lock.phase, crate::lock::Phase::Locked)
				&& app.idle.power_wait(now, dpms) == Some(std::time::Duration::ZERO);
			for (head, scene) in heads.iter_mut().zip(&mut app.scenes) {
				let sleep = idle_sleep || !scene.enabled;
				if head.asleep == sleep || head.pending.is_some() || head.power_failed {
					continue;
				}
				if let Err(error) = head.set_sleep(&commit, sleep) {
					eprintln!("KMS DPMS request failed: {error}");
					if sleep {
						if scene.enabled {
							head.power_failed = true;
						} else {
							head.asleep = true;
						}
					} else {
						head.restore(&commit)?;
						head.asleep = false;
					}
				}
				if !sleep {
					head.cursor.invalidate();
					scene.invalidate();
				}
			}
		}
		if active
			&& heads
				.iter()
				.zip(&app.scenes)
				.any(|(head, scene)| !head.asleep && scene.enabled)
		{
			let (x, _) = app.pointer_position();
			let refresh = app
				.at_x(x)
				.output
				.current_mode()
				.map_or(60, |mode| (mode.refresh / 1000).max(1) as u32);
			animation.advance(&app.cursor, start.elapsed().as_millis() as u32, refresh);
		} else {
			animation = Default::default();
		}
		feed.dispatch(&mut app, active && !heads.is_empty());
		if active && std::mem::take(&mut app.cursor_capture_dirty) {
			app.sync_cursor_capture();
		}
		if active
			&& std::mem::take(&mut app.constraint_focus_dirty)
			&& let Some(pointer) = app.seat.get_pointer()
			&& let Some(surface) = pointer.current_focus()
		{
			app.activate_constraint(&pointer, &surface);
		}
		if app.logout_requested {
			return Ok(());
		}
		if active && !heads.is_empty() {
			let position = app.pointer_position();
			let pointer = crate::pointer_image::Pointer::new(
				&app.cursor,
				position,
				app.at_x(position.0).scale,
			);
			for (head, scene) in heads.iter_mut().zip(&app.scenes) {
				if scene.enabled
					&& !head.asleep && let Some((seq, update)) = head.cursor.stage(
					&card,
					&head.output,
					head.has_hw_cursor,
					scene,
					&pointer,
					stats,
				) {
					commit.submit_cursor(head.output.crtc, seq, update);
				}
			}
		}
		capture::dispatch(&mut app, &card, &mut heads, active);
		if active && heads.is_empty() && app.lock.pending_epoch().is_some() {
			// The headless placeholder scene never receives a page flip.
			app.lock.resize_outputs(0);
			app.lock.confirm_if_ready();
		}
		display.flush_clients()?;
		if let Err(error) = feed.publish(&app, heads.len(), incoming) {
			eprintln!("Shell snapshot failed: {error}");
		}
		if active {
			let now = Instant::now();
			for (i, head) in heads.iter_mut().enumerate() {
				let scene = &mut app.scenes[i];
				if !scene.enabled {
					continue;
				}
				let qualifying_hdr = scene.fullscreen
					&& scene
						.mapped
						.as_ref()
						.is_some_and(|s| crate::color::protocol::surface_color_state(s).is_hdr());
				if scene.color.tick_auto_hdr(qualifying_hdr, now) || scene.color.needs_apply {
					scene.color.needs_apply = false;
					let clock_mhz = f64::from(head.output.mode.clock()) / 1000.0;
					let encoding = if head.output.name.starts_with("DP-")
						|| head.output.name.starts_with("eDP-")
					{
						crate::color::WireEncoding::Dp8b10b
					} else {
						crate::color::WireEncoding::HdmiTmds
					};
					let req_bpc = if scene.color.output.mode.is_hdr() {
						crate::color::WireBpc::Bpc10
					} else {
						crate::color::WireBpc::Bpc8
					};
					scene.color.replan(clock_mhz, encoding, req_bpc, 8);
					head.renderer.set_color_state(
						crate::color::SourceColorState::srgb_default(),
						scene.color.output,
						scene.color.plan.wire_bpc.bits(),
						scene.color.plan.dither_mode,
					);
					let mut backend = atomic::DrmColorBackend::with_props(
						&card,
						&commit,
						head.output.connector,
						&mut head.color_props,
					);
					if let Err(err) = scene.color.commit_kms_state(
						head.output.name.clone(),
						0x3432_5258,
						&mut backend,
					) {
						eprintln!("KMS color commit error on {}: {err}", head.output.name);
					}
					scene.invalidate();
					feed.mark_dirty();
				}
			}
			// Each submitted frame wakes the loop on page flip. No idle timer.
			let settling = app.swipe.advance(Instant::now());
			let slide = app.slide_progress();
			if settling && stats {
				eprintln!("KMS settle offset={slide:.8}");
			}
			if slide != previous_slide || settling {
				for scene in &mut app.scenes {
					scene.invalidate();
				}
				if slide == 0. {
					for head in &mut heads {
						head.renderer.previews.clear();
					}
				}
				previous_slide = slide;
			}
			let locked = app.is_locked();
			for (i, head) in heads.iter_mut().enumerate() {
				if head.asleep || !app.scenes[i].enabled {
					continue;
				}
				let scene = &mut app.scenes[i];
				let needs_frame = scene.dirty || scene.rim_dirty || head.cursor.dirty;
				let can_submit = head.pending.is_none() && head.queued.is_none();
				let can_prepare = head.pending.is_some() && head.queued.is_none() && !locked;
				if needs_frame && (can_submit || can_prepare) {
					let rim_only = !scene.dirty && scene.rim_dirty;
					if !locked && slide != 0. {
						head.renderer.slide(&app, i, slide);
					}
					let (px, py) = app.pointer_position();
					let scene = &mut app.scenes[i];
					let lock_view = locked.then(|| app.lock.for_output(&scene.output));
					let flags = effects.load(std::sync::atomic::Ordering::Acquire);
					head.renderer
						.set_preferences(meniscus_core::theme::Preferences {
							reduced_transparency: flags & 1 != 0,
							power_saver: flags & 2 != 0,
							high_contrast: flags & 4 != 0,
							compositor_blur: meniscus_core::theme::BlurCapability::Supported,
							..Default::default()
						});
					let origin = scene.output.current_location();
					head.renderer.set_cursor_light(Some((
						px - f64::from(origin.x),
						py - f64::from(origin.y),
					)));
					let seq = head.next_flip_seq;
					head.next_flip_seq = head.next_flip_seq.wrapping_add(1);
					let prime::SubmitResult::Submitted = head.submit(
						&card,
						&commit,
						seq,
						scene,
						&mut app.parked,
						&app.window_children,
						lock_view,
						!locked && slide != 0.,
					)?;
					let tones = head.renderer.drain_tone_samples();
					if !tones.is_empty() {
						app.light.publish_tones(tones, Instant::now());
					}
					let (ink_hints, ink_coverage) = head.renderer.drain_ink_hints();
					if !ink_hints.is_empty() {
						app.light.publish_ink_hints(ink_hints);
					}
					if !ink_coverage.is_empty() {
						app.light.publish_ink_coverage(ink_coverage);
					}
					// Only release frame callbacks when the scene actually
					// changed; compositor-only rim/cursor redraws must not
					// wake up rshell or client apps at 60 Hz.
					if scene.dirty {
						let mut callbacks = scene.callbacks();
						if let Some(Some(entry)) = lock_view {
							callbacks.collect(&entry.surface);
						}
						callbacks.complete(start.elapsed().as_millis() as u32);
					}
					let flip_state = PendingFlip {
						seq,
						feedback: presentation::Feedback::submitted(
							scene,
							lock_view,
							&app.window_children,
						),
						scene_changed: scene.dirty || rim_only,
						cursor_changed: head.cursor.dirty,
						callbacks: Default::default(),
						lock_epoch: app.lock.pending_epoch(),
						started: Instant::now(),
					};
					if head.pending.is_none() {
						head.pending = Some(flip_state);
					} else {
						head.queued = Some(flip_state);
					}
					scene.dirty = false;
					scene.rim_dirty = false;
					scene.rim_tiles.clear();
					scene.changed_tiles.clear();
					scene.changed_panels.clear();
					scene.pending_damage.clear();
					head.cursor.dirty = false;
				}
			}
		}
	}
}

#[test]
fn test_kms_flip_stalled_respects_timeout() {
	let started = Instant::now();
	assert!(!flip_stalled(started, started));
	assert!(!flip_stalled(
		started,
		started + FLIP_TIMEOUT - Duration::from_millis(1)
	));
	assert!(flip_stalled(started, started + FLIP_TIMEOUT));
	assert!(flip_stalled(
		started,
		started + FLIP_TIMEOUT + Duration::from_secs(1)
	));
}
