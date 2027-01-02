//! Hold the client buffer until the replacement page flip has completed.
use super::{
	Card, DisplayHead,
	plane::PlaneRect,
	thread::{CommitHandle, PrimaryCommit},
};
use crate::{Result, direct::Frame, outputs::Scene};
use drm::{
	buffer::{self, Buffer, DrmFourcc},
	control::{Device, framebuffer},
};
use smithay::backend::allocator::Buffer as _;
use smithay::backend::allocator::{Format, Fourcc, Modifier};
use std::collections::VecDeque;
use std::rc::Rc;

fn direct_skip_reason(
	scanout_ok: bool,
	has_cursor: bool,
	plain: bool,
	format_ok: bool,
	scaled: bool,
	size_matches: bool,
) -> &'static str {
	// A non-scaled frame that reaches here must mismatch in size; the
	// caller only skips direct scanout when the size check fails.
	let _ = size_matches;
	if !scanout_ok {
		"color_transform"
	} else if has_cursor {
		"software_cursor"
	} else if !plain {
		"modifier"
	} else if !format_ok {
		"format"
	} else if scaled {
		"scaled"
	} else {
		"size_mismatch"
	}
}

fn scanout_format(format: Format) -> Option<(DrmFourcc, u32)> {
	if format.modifier != Modifier::Linear {
		return None;
	}
	match format.code {
		Fourcc::Xrgb8888 => Some((DrmFourcc::Xrgb8888, 24)),
		Fourcc::Argb8888 => Some((DrmFourcc::Argb8888, 32)),
		Fourcc::Xbgr8888 => Some((DrmFourcc::Xbgr8888, 24)),
		Fourcc::Abgr8888 => Some((DrmFourcc::Abgr8888, 32)),
		_ => None,
	}
}

fn valid_direct_layout(dma: &smithay::backend::allocator::dmabuf::Dmabuf) -> bool {
	!dma.y_inverted()
		&& dma.num_planes() == 1
		&& dma.offsets().next() == Some(0)
		&& dma.strides().next().is_some_and(|s| s >= dma.width() * 4)
}

#[expect(
	clippy::too_many_arguments,
	reason = "mirrors PlaneRect::clipped_scaled parameters plus log context"
)]
fn scaled_plane_rect(
	fb: framebuffer::Handle,
	src: [f64; 4],
	buffer: (u32, u32),
	origin: (i32, i32),
	size: (u32, u32),
	output_size: (u32, u32),
	transform: smithay::reexports::wayland_server::protocol::wl_output::Transform,
	label: &str,
	stats: bool,
) -> Option<PlaneRect> {
	let Some(rotation) = super::plane::drm_rotation(transform) else {
		if stats {
			eprintln!("{label} skipped reason=unsupported_transform");
		}
		return None;
	};
	let Some(rect) =
		PlaneRect::clipped_scaled(fb, src, buffer, origin, size, output_size, rotation)
	else {
		if stats {
			eprintln!("{label} skipped reason=scaled_clip");
		}
		return None;
	};
	Some(rect)
}
/// True when a lone mapped toplevel owns the whole output with nothing else
/// competing: no panels, popups, X11 overlays, or floating state, and the single
/// tile covers the full area. Child subsurfaces are allowed; gamescope relies on
/// this to scan out its content layer.
fn fullscreen_owns_output(scene: &Scene, lone_overlay: bool) -> bool {
	scene.fullscreen
		&& scene.tiles.len() == 1
		&& !scene.floating
		&& !lone_overlay
		&& !scene.has_panels()
		&& !scene.has_window_popups()
		&& scene.x11_overlays.is_empty()
		&& scene.mapped.as_ref().is_some_and(|mapped| {
			let (surface, rect) = &scene.tiles[0];
			surface == mapped && *rect == scene.full_area()
		})
}
fn lone_fullscreen(
	scene: &Scene,
	lone_overlay: bool,
	children: &crate::layers::WindowChildren,
) -> bool {
	fullscreen_owns_output(scene, lone_overlay)
		&& scene
			.mapped
			.as_ref()
			.is_some_and(|mapped| children.get(mapped).is_none_or(|subs| subs.is_empty()))
}
struct Imported<'a> {
	frame: &'a Frame,
	handle: buffer::Handle,
	format: DrmFourcc,
	pitch: u32,
}
impl Buffer for Imported<'_> {
	fn size(&self) -> (u32, u32) {
		(self.frame.dma.width(), self.frame.dma.height())
	}
	fn format(&self) -> DrmFourcc {
		self.format
	}
	fn pitch(&self) -> u32 {
		self.pitch
	}
	fn handle(&self) -> buffer::Handle {
		self.handle
	}
}

pub(super) struct ScanoutBuffer {
	pub fb: framebuffer::Handle,
	_frame: Rc<Frame>,
}

/// Tracks the direct-scanout buffer currently on the CRTC and any submitted
/// primary-plane commits awaiting page-flip completion.
#[derive(Default)]
pub(super) struct DirectBuffers {
	on_screen: Option<ScanoutBuffer>,
	in_flight: VecDeque<(u64, Option<ScanoutBuffer>)>,
}

impl DirectBuffers {
	pub(super) fn has_on_screen(&self) -> bool {
		self.on_screen.is_some()
	}

	pub(super) fn active_frame(&self) -> Option<&ScanoutBuffer> {
		self.on_screen.as_ref()
	}

	pub(super) fn active_fb(&self) -> Option<framebuffer::Handle> {
		self.on_screen.as_ref().map(|buf| buf.fb)
	}

	pub(super) fn push_submitted(&mut self, seq: u64, direct: Option<ScanoutBuffer>) {
		self.in_flight.push_back((seq, direct));
	}

	pub(super) fn on_flip_complete(&mut self, card: &Card, seq: Option<u64>) -> Result<()> {
		let next = match seq {
			Some(target) => {
				let Some(pos) = self.in_flight.iter().position(|(s, _)| *s == target) else {
					return Ok(());
				};
				for _ in 0..pos {
					if let Some((_, Some(skipped))) = self.in_flight.pop_front() {
						card.destroy_framebuffer(skipped.fb)?;
					}
				}
				self.in_flight.pop_front().and_then(|(_, buf)| buf)
			}
			None => match self.in_flight.pop_front() {
				Some((_, buf)) => buf,
				None => return Ok(()),
			},
		};
		let old = std::mem::replace(&mut self.on_screen, next);
		if let Some(old) = old {
			card.destroy_framebuffer(old.fb)?;
		}
		Ok(())
	}

	pub(super) fn on_primary_failed(&mut self, card: &Card, seq: u64) -> Result<()> {
		let Some(pos) = self.in_flight.iter().position(|(s, _)| *s == seq) else {
			return Ok(());
		};
		if let Some((_, Some(failed))) = self.in_flight.remove(pos) {
			card.destroy_framebuffer(failed.fb)?;
		}
		Ok(())
	}

	pub(super) fn clear_all(&mut self, card: &Card) -> Result<()> {
		let mut first_err = None;
		if let Some(old) = self.on_screen.take()
			&& let Err(err) = card.destroy_framebuffer(old.fb)
			&& first_err.is_none()
		{
			first_err = Some(err);
		}
		while let Some((_, direct)) = self.in_flight.pop_front() {
			if let Some(old) = direct
				&& let Err(err) = card.destroy_framebuffer(old.fb)
				&& first_err.is_none()
			{
				first_err = Some(err);
			}
		}
		if let Some(err) = first_err {
			return Err(err.into());
		}
		Ok(())
	}
}

pub(super) enum SubmitResult {
	Submitted,
}

impl DisplayHead {
	fn submit_direct(
		&self,
		card: &Card,
		commit: &CommitHandle,
		seq: u64,
		frame: &Rc<Frame>,
		(format, depth): (DrmFourcc, u32),
		make_rect: impl FnOnce(framebuffer::Handle) -> Option<PlaneRect>,
	) -> Result<Option<ScanoutBuffer>> {
		let fd = frame.dma.handles().next().ok_or("missing DMA-BUF plane")?;
		let pitch = frame.dma.strides().next().ok_or("missing DMA-BUF stride")?;
		let handle = card.prime_fd_to_buffer(fd)?;
		let result = card.add_framebuffer(
			&Imported {
				frame,
				handle,
				format,
				pitch,
			},
			depth,
			32,
		);
		let close_err = card.close_buffer(handle).err();
		let fb = result?;
		if let Some(err) = close_err {
			eprintln!("KMS prime close_buffer failed: {err}");
		}
		let Some(rect) = make_rect(fb) else {
			card.destroy_framebuffer(fb)?;
			return Ok(None);
		};
		if let Err(err) = commit.test_plane(self.output.crtc, rect) {
			if super::plane::is_busy(&err) {
				if self.renderer.stats {
					eprintln!("KMS direct scanout skipped reason=busy");
				}
			} else {
				eprintln!("KMS direct scanout unavailable: {err}");
			}
			card.destroy_framebuffer(fb)?;
			return Ok(None);
		}
		commit.submit_primary(self.output.crtc, PrimaryCommit { seq, rect });
		Ok(Some(ScanoutBuffer {
			fb,
			_frame: frame.clone(),
		}))
	}

	#[expect(
		clippy::too_many_arguments,
		reason = "single rendering and submission path for primary plane flips"
	)]
	pub(super) fn submit(
		&mut self,
		card: &Card,
		commit: &CommitHandle,
		seq: u64,
		app: &mut Scene,
		parked: &mut [crate::outputs::Parked],
		children: &crate::layers::WindowChildren,
		lock: Option<Option<&crate::lock::Entry>>,
		sliding: bool,
	) -> Result<SubmitResult> {
		self.submit_inner(card, commit, seq, app, parked, children, lock, sliding)
	}

	#[expect(
		clippy::too_many_arguments,
		reason = "keeps lock, direct, and composed rendering on one path"
	)]
	fn submit_inner(
		&mut self,
		card: &Card,
		commit: &CommitHandle,
		seq: u64,
		app: &mut Scene,
		parked: &mut [crate::outputs::Parked],
		children: &crate::layers::WindowChildren,
		lock: Option<Option<&crate::lock::Entry>>,
		sliding: bool,
	) -> Result<SubmitResult> {
		let stats = self.renderer.stats;
		if let Some(entry) = lock {
			self.renderer.release_blur();
			let frame = entry.and_then(|e| e.frame.as_ref());
			let blit = entry.and_then(|e| {
				e.frame
					.as_ref()
					.and_then(|(w, h, _)| app.surface_blit(&e.surface, *w, *h))
			});
			let (buffer, fb) = &mut self.buffers[self.back];
			let pitch = buffer.pitch() as usize;
			self.renderer.render(
				frame,
				blit,
				card.map_dumb_buffer(buffer)?.as_mut(),
				pitch,
				self.cursor.overlay.as_ref(),
				true,
			)?;
			let ready_fb = *fb;
			let (w, h) = self.output.mode.size();
			let rect = PlaneRect::full(ready_fb, (u32::from(w), u32::from(h)));
			commit.submit_primary(self.output.crtc, PrimaryCommit { seq, rect });
			self.direct.push_submitted(seq, None);
			self.back = (self.back + 1) % super::BUFFER_COUNT;
			return Ok(SubmitResult::Submitted);
		}
		if !sliding {
			self.renderer.prune_panels(app, children);
			if !app.has_panels()
				&& !app.has_window_popups()
				&& (!app.floating || app.tiles.len() < 2)
			{
				self.renderer.release_blur();
			}
		}
		let lone_overlay = app.lone_overlay(children).is_some();
		let fullscreen_only = lone_fullscreen(app, lone_overlay, children);
		let composed = !fullscreen_only
			&& (app.has_panels()
				|| !app.tiles.is_empty()
				|| app.has_window_popups()
				|| !app.x11_overlays.is_empty()
				|| lone_overlay);
		let refresh = app.dirty;
		let rim_only = !refresh && app.rim_dirty;
		let mut fullscreen_direct_uploaded = false;
		let (w, h) = self.output.mode.size();
		// Color-management decision shared by every direct-scanout path.
		let source_state = app
			.mapped
			.as_ref()
			.map(crate::color::protocol::surface_color_state)
			.unwrap_or_else(crate::color::SourceColorState::srgb_default);
		let target_state = app.color.output.as_target();
		let flags = crate::color::TransformFlags::for_output(
			app.color.output.tone_map,
			app.color.output.night_light_kelvin,
			app.color.plan.wire_bpc.bits(),
			app.color.plan.dither_mode,
			app.color.output.calibration.enabled,
		);
		let transform = app
			.color
			.cache
			.get_or_compile(source_state, target_state, flags);
		let scanout_ok = crate::color::validate_direct_scanout(
			&source_state,
			8,
			&transform,
			&app.color.plan,
			&app.color.plane_caps,
		) == crate::color::DirectScanoutDecision::Allowed;
		// gamescope content-layer direct scanout. A clean fullscreen gamescope
		// scene whose base content layer maps 1:1 onto the output bypasses
		// composition. Everything else falls through to the ordinary path.
		if !sliding && refresh && app.gamescope && fullscreen_owns_output(app, lone_overlay) {
			let outcome = crate::gamescope::select(app, children, (u32::from(w), u32::from(h)));
			let skipped = match outcome.decision {
				crate::gamescope::Decision::Scaled(_) if outcome.scaled.is_none() => {
					Some("scaled_geometry_unavailable")
				}
				crate::gamescope::Decision::Scanout(_) | crate::gamescope::Decision::Scaled(_) => {
					if !scanout_ok {
						Some("color_transform")
					} else if self.cursor.overlay.is_some() {
						Some("software_cursor")
					} else {
						None
					}
				}
				crate::gamescope::Decision::Compose(reason) => Some(reason),
			};
			if let Some(reason) = skipped {
				if stats {
					eprintln!("KMS gamescope direct skipped reason={reason}");
				}
			} else if let Some(frame) = outcome.frame {
				let layout_ok = valid_direct_layout(&frame.dma);
				if !layout_ok {
					if stats {
						eprintln!("KMS gamescope direct skipped reason=layout");
					}
				} else if let Some(direct_format) = scanout_format(frame.dma.format()) {
					let output_size = (u32::from(w), u32::from(h));
					let scaled_layer = outcome.scaled;
					let is_scaled =
						matches!(outcome.decision, crate::gamescope::Decision::Scaled(_));
					match self.submit_direct(card, commit, seq, &frame, direct_format, |fb| {
						let layer = if is_scaled {
							scaled_layer?
						} else {
							return Some(PlaneRect::full(fb, output_size));
						};
						scaled_plane_rect(
							fb,
							layer.src,
							layer.buffer,
							layer.origin,
							layer.size,
							output_size,
							layer.transform,
							"KMS gamescope direct",
							stats,
						)
					}) {
						Ok(Some(next)) => {
							self.direct.push_submitted(seq, Some(next));
							if stats {
								eprintln!("KMS gamescope direct upload_bytes=0");
							}
							return Ok(SubmitResult::Submitted);
						}
						Ok(None) => {}
						Err(error) => {
							eprintln!("KMS gamescope direct scanout unavailable: {error}");
						}
					}
				} else if stats {
					eprintln!("KMS gamescope direct skipped reason=format");
				}
			} else if stats {
				eprintln!("KMS gamescope direct skipped reason=format");
			}
		}
		if !sliding
			&& refresh
			&& let Some(frame) = &app.direct
		{
			let scaled = app.blit(frame.dma.width(), frame.dma.height()).is_some();
			let size_matches =
				frame.dma.width() == u32::from(w) && frame.dma.height() == u32::from(h);
			let direct_format = scanout_format(frame.dma.format());
			let output_size = (u32::from(w), u32::from(h));
			if scanout_ok
				&& !composed && self.cursor.overlay.is_none()
				&& let Some(direct_format) = direct_format
			{
				if frame.plain && !scaled && size_matches {
					match self.submit_direct(card, commit, seq, frame, direct_format, |fb| {
						Some(PlaneRect::full(fb, output_size))
					}) {
						Ok(Some(next)) => {
							self.direct.push_submitted(seq, Some(next));
							if stats {
								eprintln!("KMS direct upload_bytes=0");
							}
							return Ok(SubmitResult::Submitted);
						}
						Ok(None) => {}
						Err(error) => eprintln!("KMS direct scanout unavailable: {error}"),
					}
				} else if !valid_direct_layout(&frame.dma) {
					if stats {
						eprintln!("KMS direct skipped reason=layout");
					}
				} else if let Some(surface) = app.mapped.as_ref()
					&& !crate::material::has_hint_tree(surface)
					&& let Some(blit) =
						app.surface_blit(surface, frame.dma.width(), frame.dma.height())
					&& blit.opaque && blit.origin[0] <= 0
					&& blit.origin[1] <= 0
					&& blit.origin[0].saturating_add_unsigned(blit.dst[0]) >= i32::from(w)
					&& blit.origin[1].saturating_add_unsigned(blit.dst[1]) >= i32::from(h)
				{
					let src = blit.src.map(f64::from);
					let buffer = (frame.dma.width(), frame.dma.height());
					let origin = (blit.origin[0], blit.origin[1]);
					let dst = (blit.dst[0], blit.dst[1]);
					let transform = crate::gamescope::surface_transform(surface);
					match self.submit_direct(card, commit, seq, frame, direct_format, |fb| {
						scaled_plane_rect(
							fb,
							src,
							buffer,
							origin,
							dst,
							output_size,
							transform,
							"KMS direct",
							stats,
						)
					}) {
						Ok(Some(next)) => {
							self.direct.push_submitted(seq, Some(next));
							if stats {
								eprintln!("KMS direct upload_bytes=0");
							}
							return Ok(SubmitResult::Submitted);
						}
						Ok(None) => {}
						Err(error) => eprintln!("KMS direct scanout unavailable: {error}"),
					}
				} else if stats {
					let reason = direct_skip_reason(
						scanout_ok,
						self.cursor.overlay.is_some(),
						frame.plain,
						true,
						scaled,
						size_matches,
					);
					eprintln!("KMS direct skipped reason={reason}");
				}
			} else if stats && !composed {
				let reason = direct_skip_reason(
					scanout_ok,
					self.cursor.overlay.is_some(),
					frame.plain,
					direct_format.is_some(),
					scaled,
					size_matches,
				);
				eprintln!("KMS direct skipped reason={reason}");
			}
			// Keep the DMA-BUF for zero-copy Vulkan import on both composed and
			// fullscreen paths instead of falling back to synchronous CPU staging.
			if composed
				&& (!app.tiles.is_empty() || lone_overlay)
				&& self.renderer.can_import_dmabuf(&frame.dma)
			{
				// Reused directly in compose_tiles without a CPU staging copy.
			} else if !composed
				&& self.renderer.can_import_dmabuf(&frame.dma)
				&& app
					.blit(frame.dma.width(), frame.dma.height())
					.is_some_and(|b| b.opaque)
				&& app
					.mapped
					.as_ref()
					.is_none_or(|s| !crate::material::has_hint_tree(s))
				&& self
					.renderer
					.upload_direct(frame, app.blit(frame.dma.width(), frame.dma.height()))
			{
				fullscreen_direct_uploaded = true;
			} else {
				match frame.copy() {
					Ok(pixels) => app.frame = Some(pixels),
					Err(error) => eprintln!("DMA-BUF read failed: {error}"),
				}
				app.direct = None;
				if stats {
					eprintln!("KMS DMA-BUF staging");
				}
			}
		}
		if stats && !refresh && !rim_only {
			eprintln!("KMS cursor-only app_upload_bytes=0");
		}
		if !sliding
			&& composed
			&& (refresh || (rim_only && !self.renderer.repaint_rim_only(app, parked, children)))
		{
			self.renderer.compose_tiles(app, parked, children);
		}
		let standalone_refresh = !sliding && refresh && !composed && !fullscreen_direct_uploaded;
		let (buffer, fb) = &mut self.buffers[self.back];
		if let Some(target_tex) = self.targets[self.back].as_ref() {
			self.renderer.render_to_dmabuf(
				app.frame.as_ref(),
				app.frame.as_ref().and_then(|(w, h, _)| app.blit(*w, *h)),
				target_tex,
				self.cursor.overlay.as_ref(),
				standalone_refresh,
			)?;
		} else {
			let pitch = buffer.pitch() as usize;
			self.renderer.render(
				app.frame.as_ref(),
				app.frame.as_ref().and_then(|(w, h, _)| app.blit(*w, *h)),
				card.map_dumb_buffer(buffer)?.as_mut(),
				pitch,
				self.cursor.overlay.as_ref(),
				standalone_refresh,
			)?;
		}
		let ready_fb = *fb;
		let rect = PlaneRect::full(ready_fb, (u32::from(w), u32::from(h)));
		commit.submit_primary(self.output.crtc, PrimaryCommit { seq, rect });
		self.direct.push_submitted(seq, None);
		self.back = (self.back + 1) % super::BUFFER_COUNT;
		Ok(SubmitResult::Submitted)
	}

	pub(super) fn copy_to(
		&mut self,
		card: &Card,
		region: crate::screencopy::Region,
		dst: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
		overlay_cursor: bool,
	) -> Result<()> {
		let cursor = if overlay_cursor {
			self.cursor.capture(self.output.scale.factor())
		} else if !self.direct.has_on_screen() {
			self.renderer.saved_underlay(region)?
		} else {
			None
		};
		if let Some(front) = self.direct.active_frame() {
			let (_, _, pixels) = front._frame.copy()?;
			let pitch = front._frame.dma.width() as usize * 4;
			crate::screencopy::copy_region(&pixels, pitch, region, dst, cursor.as_ref())?;
			return Ok(());
		}
		let index = (self.back + super::BUFFER_COUNT - 1) % super::BUFFER_COUNT;
		let pitch = self.buffers[index].0.pitch() as usize;
		let map = card.map_dumb_buffer(&mut self.buffers[index].0)?;
		crate::screencopy::copy_region(map.as_ref(), pitch, region, dst, cursor.as_ref())?;
		Ok(())
	}
}

#[test]
fn test_prime_direct_skip_reason() {
	// Arguments: scanout_ok, has_cursor, plain, format_ok, scaled, size_matches.
	assert_eq!(
		direct_skip_reason(false, false, true, true, false, true),
		"color_transform"
	);
	assert_eq!(
		direct_skip_reason(true, true, true, true, false, true),
		"software_cursor"
	);
	assert_eq!(
		direct_skip_reason(true, false, false, true, false, true),
		"modifier"
	);
	assert_eq!(
		direct_skip_reason(true, false, true, false, false, true),
		"format"
	);
	assert_eq!(
		direct_skip_reason(true, false, true, true, true, true),
		"scaled"
	);
	assert_eq!(
		direct_skip_reason(true, false, true, true, false, false),
		"size_mismatch"
	);
}

#[test]
fn test_prime_scanout_format_accepts_linear_bgra_orders() {
	let linear = |code| Format {
		code,
		modifier: Modifier::Linear,
	};
	assert_eq!(
		scanout_format(linear(Fourcc::Xrgb8888)),
		Some((DrmFourcc::Xrgb8888, 24))
	);
	assert_eq!(
		scanout_format(linear(Fourcc::Argb8888)),
		Some((DrmFourcc::Argb8888, 32))
	);
	assert_eq!(
		scanout_format(linear(Fourcc::Xbgr8888)),
		Some((DrmFourcc::Xbgr8888, 24))
	);
	assert_eq!(
		scanout_format(linear(Fourcc::Abgr8888)),
		Some((DrmFourcc::Abgr8888, 32))
	);
	assert_eq!(
		scanout_format(Format {
			code: Fourcc::Argb8888,
			modifier: Modifier::Invalid,
		}),
		None
	);
}

#[test]
fn test_prime_scaled_plane_rect_rejects_invalid_src() {
	let fb = framebuffer::Handle::from(std::num::NonZeroU32::MIN);
	let transform = smithay::reexports::wayland_server::protocol::wl_output::Transform::Normal;
	assert_eq!(
		scaled_plane_rect(
			fb,
			[0.0, 0.0, 0.0, 100.0],
			(100, 100),
			(0, 0),
			(100, 100),
			(100, 100),
			transform,
			"KMS direct",
			false,
		),
		None
	);
	assert!(
		scaled_plane_rect(
			fb,
			[0.0, 0.0, 2614.0, 1610.0],
			(2614, 1610),
			(0, 0),
			(2560, 1600),
			(2560, 1600),
			transform,
			"KMS direct",
			false,
		)
		.is_some()
	);
}
