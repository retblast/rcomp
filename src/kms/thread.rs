//! Dedicated DRM atomic commit thread and wake-pipe handle.
//!
//! All `atomic_commit` ioctls and `Event::PageFlip` reads run on the
//! `"rcomp-kms"` thread so the main compositor loop never blocks on the kernel
//! modesetting lock.

use super::Card;
use super::plane::{AtomicOutput, CursorPlaneUpdate, PlaneRect, is_busy};
use drm::control::{
	AtomicCommitFlags, Device, Event, Mode, atomic::AtomicModeReq, connector, crtc, property,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::{Errno, read, write};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const EBUSY_RETRY_DELAY: Duration = Duration::from_millis(4);
const EBUSY_RETRY_TIMEOUT: Timespec = Timespec {
	tv_sec: 0,
	tv_nsec: 4_000_000,
};
const MAX_CURSOR_EBUSY_RETRIES: u32 = 8;

/// A queued primary-plane page-flip request for one CRTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PrimaryCommit {
	pub seq: u64,
	pub rect: PlaneRect,
}

/// A raw connector color-property commit executed on the KMS thread.
pub(super) enum RawColorOp {
	Commit {
		flags: AtomicCommitFlags,
		connector: connector::Handle,
		max_bpc: Option<(property::Handle, u64)>,
		colorspace: Option<(property::Handle, u64)>,
		hdr_metadata: Option<(property::Handle, u64)>,
	},
}

/// Events emitted by the KMS commit thread back to the main loop.
#[derive(Debug)]
pub(super) enum KmsEvent {
	Flipped {
		crtc: crtc::Handle,
		generation: u64,
		seq: Option<u64>,
		cursor_seq: Option<u64>,
		frame: u32,
		duration: Duration,
	},
	CursorCommitted {
		crtc: crtc::Handle,
		generation: u64,
		cursor_seq: u64,
	},
	PrimaryFailed {
		crtc: crtc::Handle,
		generation: u64,
		seq: u64,
		error: String,
	},
	CursorFailed {
		crtc: crtc::Handle,
		generation: u64,
		cursor_seq: u64,
		error: String,
	},
	DeviceLost(String),
}

enum Command {
	SetActive {
		active: bool,
		ack: SyncSender<io::Result<()>>,
	},
	RegisterOutput {
		crtc: crtc::Handle,
		generation: u64,
		atomic: Box<AtomicOutput>,
		ack: SyncSender<io::Result<()>>,
	},
	ResetOutput {
		crtc: crtc::Handle,
		ack: SyncSender<io::Result<()>>,
	},
	EnableOutput {
		crtc: crtc::Handle,
		mode: Mode,
		rect: PlaneRect,
		ack: SyncSender<io::Result<()>>,
	},
	DisableOutput {
		crtc: crtc::Handle,
		ack: SyncSender<io::Result<()>>,
	},
	SetPower {
		crtc: crtc::Handle,
		active: bool,
		ack: SyncSender<io::Result<()>>,
	},
	CommitColor {
		op: RawColorOp,
		ack: SyncSender<io::Result<()>>,
	},
	TestPlane {
		crtc: crtc::Handle,
		rect: PlaneRect,
		ack: SyncSender<io::Result<()>>,
	},
	SubmitPrimary {
		crtc: crtc::Handle,
		commit: PrimaryCommit,
	},
	SubmitCursor {
		crtc: crtc::Handle,
		cursor_seq: u64,
		update: CursorPlaneUpdate,
	},
	ClearCursor {
		crtc: crtc::Handle,
	},
	ClearInFlight {
		crtc: crtc::Handle,
	},
	Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlushAction {
	Primary {
		commit: PrimaryCommit,
		cursor: Option<(u64, CursorPlaneUpdate)>,
	},
	Cursor {
		cursor_seq: u64,
		update: CursorPlaneUpdate,
	},
}

/// Per-CRTC commit mailbox state machine.
///
/// Tracks whether a page flip is currently in flight, preserves submitted
/// primary commits in FIFO order so an EBUSY retry never drops an earlier
/// sequence number, and holds one latest-wins pending cursor update.
#[derive(Clone, Debug, Default)]
struct CrtcMailbox {
	in_flight: bool,
	in_flight_seq: Option<u64>,
	in_flight_cursor_seq: Option<u64>,
	pending_primary: VecDeque<PrimaryCommit>,
	pending_cursor: Option<(u64, CursorPlaneUpdate)>,
	retry_pending: bool,
	retry_after: Option<Instant>,
	cursor_ebusy_retries: u32,
}

impl CrtcMailbox {
	fn submit_primary(&mut self, commit: PrimaryCommit) {
		self.pending_primary.push_back(commit);
	}

	fn submit_cursor(&mut self, cursor_seq: u64, update: CursorPlaneUpdate) {
		self.pending_cursor = Some((cursor_seq, update));
		self.cursor_ebusy_retries = 0;
	}

	fn clear_cursor(&mut self) {
		self.pending_cursor = None;
		self.cursor_ebusy_retries = 0;
		if self.pending_primary.is_empty() {
			self.retry_pending = false;
			self.retry_after = None;
		}
	}

	fn next_action(&self) -> Option<FlushAction> {
		if self.in_flight {
			return None;
		}
		if let Some(commit) = self.pending_primary.front().copied() {
			return Some(FlushAction::Primary {
				commit,
				cursor: self.pending_cursor,
			});
		}
		if let Some((cursor_seq, update)) = self.pending_cursor {
			return Some(FlushAction::Cursor { cursor_seq, update });
		}
		None
	}

	fn mark_primary_submitted(&mut self, seq: u64, cursor_seq: Option<u64>) {
		if self.pending_primary.front().is_some_and(|c| c.seq == seq) {
			self.pending_primary.pop_front();
		}
		if cursor_seq.is_some() {
			self.pending_cursor = None;
			self.cursor_ebusy_retries = 0;
		}
		self.in_flight = true;
		self.in_flight_seq = Some(seq);
		self.in_flight_cursor_seq = cursor_seq;
		self.retry_pending = false;
		self.retry_after = None;
	}

	fn mark_cursor_submitted(&mut self) {
		self.pending_cursor = None;
		self.cursor_ebusy_retries = 0;
		self.retry_pending = false;
		self.retry_after = None;
	}

	fn on_ebusy(&mut self, now: Instant) {
		self.retry_pending = true;
		self.retry_after = Some(now + EBUSY_RETRY_DELAY);
	}

	fn on_cursor_ebusy(&mut self, now: Instant) -> bool {
		self.cursor_ebusy_retries = self.cursor_ebusy_retries.saturating_add(1);
		if self.cursor_ebusy_retries >= MAX_CURSOR_EBUSY_RETRIES {
			self.on_cursor_failed();
			return false;
		}
		self.on_ebusy(now);
		true
	}

	fn on_primary_failed(&mut self) {
		self.pending_primary.pop_front();
		self.retry_pending = false;
		self.retry_after = None;
	}

	fn on_cursor_failed(&mut self) {
		self.pending_cursor = None;
		self.cursor_ebusy_retries = 0;
		self.retry_pending = false;
		self.retry_after = None;
	}

	fn on_page_flip(&mut self) -> (Option<u64>, Option<u64>) {
		self.in_flight = false;
		(self.in_flight_seq.take(), self.in_flight_cursor_seq.take())
	}

	fn clear_in_flight(&mut self) {
		self.in_flight = false;
		self.in_flight_seq = None;
		self.in_flight_cursor_seq = None;
		self.pending_primary.clear();
		self.pending_cursor = None;
		self.cursor_ebusy_retries = 0;
		self.retry_pending = false;
		self.retry_after = None;
	}
}

struct OutputSlot {
	generation: u64,
	powered: bool,
	atomic: AtomicOutput,
	mailbox: CrtcMailbox,
}

/// Handle owned by the main thread to talk to the `"rcomp-kms"` thread.
pub(super) struct CommitHandle {
	cmd_tx: Sender<Command>,
	cmd_wake_wr: OwnedFd,
	evt_rx: Receiver<KmsEvent>,
	evt_wake_rd: OwnedFd,
	join: Option<JoinHandle<()>>,
}

impl CommitHandle {
	/// Spawn the dedicated `"rcomp-kms"` commit thread using a cloned card fd.
	pub(super) fn spawn(card: &Card) -> io::Result<Self> {
		let cloned_card = Card(card.0.try_clone()?);
		let (cmd_wake_rd, cmd_wake_wr) = wake_pair()?;
		let (evt_wake_rd, evt_wake_wr) = wake_pair()?;
		let (cmd_tx, cmd_rx) = mpsc::channel();
		let (evt_tx, evt_rx) = mpsc::channel();

		let join = thread::Builder::new()
			.name("rcomp-kms".into())
			.spawn(move || {
				run_kms_thread(cloned_card, cmd_rx, cmd_wake_rd, evt_tx, evt_wake_wr);
			})?;

		Ok(Self {
			cmd_tx,
			cmd_wake_wr,
			evt_rx,
			evt_wake_rd,
			join: Some(join),
		})
	}

	/// Readable fd that signals when `drain_events()` has pending events.
	pub(super) fn wake_fd(&self) -> BorrowedFd<'_> {
		self.evt_wake_rd.as_fd()
	}

	/// Drain the event wake pipe and return all queued `KmsEvent`s.
	pub(super) fn drain_events(&self) -> Vec<KmsEvent> {
		drain_pipe(&self.evt_wake_rd);
		let mut events = Vec::new();
		while let Ok(evt) = self.evt_rx.try_recv() {
			events.push(evt);
		}
		events
	}

	pub(super) fn set_active(&self, active: bool) -> io::Result<()> {
		self.send_sync(|ack| Command::SetActive { active, ack })
	}

	pub(super) fn register_output(
		&self,
		crtc: crtc::Handle,
		generation: u64,
		atomic: AtomicOutput,
	) -> io::Result<()> {
		self.send_sync(|ack| Command::RegisterOutput {
			crtc,
			generation,
			atomic: Box::new(atomic),
			ack,
		})
	}

	pub(super) fn reset_output(&self, crtc: crtc::Handle) -> io::Result<()> {
		self.send_sync(|ack| Command::ResetOutput { crtc, ack })
	}

	pub(super) fn enable_output(
		&self,
		crtc: crtc::Handle,
		mode: Mode,
		rect: PlaneRect,
	) -> io::Result<()> {
		self.send_sync(|ack| Command::EnableOutput {
			crtc,
			mode,
			rect,
			ack,
		})
	}

	pub(super) fn disable_output(&self, crtc: crtc::Handle) -> io::Result<()> {
		self.send_sync(|ack| Command::DisableOutput { crtc, ack })
	}

	pub(super) fn set_power(&self, crtc: crtc::Handle, active: bool) -> io::Result<()> {
		self.send_sync(|ack| Command::SetPower { crtc, active, ack })
	}

	pub(super) fn commit_color(&self, op: RawColorOp) -> io::Result<()> {
		self.send_sync(|ack| Command::CommitColor { op, ack })
	}

	pub(super) fn test_plane(&self, crtc: crtc::Handle, rect: PlaneRect) -> io::Result<()> {
		self.send_sync(|ack| Command::TestPlane { crtc, rect, ack })
	}

	pub(super) fn submit_primary(&self, crtc: crtc::Handle, commit: PrimaryCommit) {
		if self
			.cmd_tx
			.send(Command::SubmitPrimary { crtc, commit })
			.is_ok()
		{
			signal_pipe(&self.cmd_wake_wr);
		}
	}

	pub(super) fn submit_cursor(
		&self,
		crtc: crtc::Handle,
		cursor_seq: u64,
		update: CursorPlaneUpdate,
	) {
		if self
			.cmd_tx
			.send(Command::SubmitCursor {
				crtc,
				cursor_seq,
				update,
			})
			.is_ok()
		{
			signal_pipe(&self.cmd_wake_wr);
		}
	}

	pub(super) fn clear_cursor(&self, crtc: crtc::Handle) {
		if self.cmd_tx.send(Command::ClearCursor { crtc }).is_ok() {
			signal_pipe(&self.cmd_wake_wr);
		}
	}

	pub(super) fn clear_in_flight(&self, crtc: crtc::Handle) {
		if self.cmd_tx.send(Command::ClearInFlight { crtc }).is_ok() {
			signal_pipe(&self.cmd_wake_wr);
		}
	}

	fn send_sync(
		&self,
		make_cmd: impl FnOnce(SyncSender<io::Result<()>>) -> Command,
	) -> io::Result<()> {
		let (ack_tx, ack_rx) = mpsc::sync_channel(1);
		self.cmd_tx
			.send(make_cmd(ack_tx))
			.map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "KMS thread stopped"))?;
		signal_pipe(&self.cmd_wake_wr);
		ack_rx
			.recv()
			.map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "KMS thread stopped"))?
	}
}

impl Drop for CommitHandle {
	fn drop(&mut self) {
		let _ = self.cmd_tx.send(Command::Shutdown);
		signal_pipe(&self.cmd_wake_wr);
		if let Some(join) = self.join.take() {
			let _ = join.join();
		}
	}
}

fn wake_pair() -> io::Result<(OwnedFd, OwnedFd)> {
	let (rd, wr) = UnixStream::pair()?;
	rd.set_nonblocking(true)?;
	wr.set_nonblocking(true)?;
	Ok((OwnedFd::from(rd), OwnedFd::from(wr)))
}

fn signal_pipe(fd: &OwnedFd) {
	let byte = [1u8; 1];
	let _ = write(fd, &byte);
}

fn drain_pipe(fd: &OwnedFd) {
	let mut buf = [0u8; 64];
	loop {
		match read(fd, &mut buf) {
			Ok(0) => break,
			Ok(_) => continue,
			Err(Errno::AGAIN | Errno::INTR) => break,
			Err(_) => break,
		}
	}
}

fn emit_event(evt_tx: &Sender<KmsEvent>, evt_wake_wr: &OwnedFd, event: KmsEvent) {
	if evt_tx.send(event).is_ok() {
		signal_pipe(evt_wake_wr);
	}
}

fn run_kms_thread(
	card: Card,
	cmd_rx: Receiver<Command>,
	cmd_wake_rd: OwnedFd,
	evt_tx: Sender<KmsEvent>,
	evt_wake_wr: OwnedFd,
) {
	let mut outputs: HashMap<crtc::Handle, OutputSlot> = HashMap::new();
	let mut active = true;
	let mut running = true;

	while running {
		let needs_retry = active
			&& outputs
				.values()
				.any(|slot| slot.powered && slot.mailbox.retry_pending);
		let timeout = if needs_retry {
			Some(&EBUSY_RETRY_TIMEOUT)
		} else {
			None
		};

		let mut poll_fds = [
			PollFd::new(&cmd_wake_rd, PollFlags::IN),
			PollFd::new(&card, PollFlags::IN),
		];
		match poll(&mut poll_fds, timeout) {
			Ok(_) => {}
			Err(Errno::INTR) => continue,
			Err(err) => {
				emit_event(
					&evt_tx,
					&evt_wake_wr,
					KmsEvent::DeviceLost(format!("KMS poll failed: {err}")),
				);
				break;
			}
		}

		let cmd_ready = poll_fds[0].revents().contains(PollFlags::IN);
		let drm_ready = poll_fds[1].revents().contains(PollFlags::IN);

		if cmd_ready {
			drain_pipe(&cmd_wake_rd);
			while let Ok(cmd) = cmd_rx.try_recv() {
				match cmd {
					Command::SetActive {
						active: new_active,
						ack,
					} => {
						active = new_active;
						let _ = ack.send(Ok(()));
					}
					Command::RegisterOutput {
						crtc,
						generation,
						atomic,
						ack,
					} => {
						if let Some(mut previous) = outputs.insert(
							crtc,
							OutputSlot {
								generation,
								powered: false,
								atomic: *atomic,
								mailbox: CrtcMailbox::default(),
							},
						) {
							previous.atomic.destroy_mode_blob(&card);
						}
						let _ = ack.send(Ok(()));
					}
					Command::ResetOutput { crtc, ack } => {
						if let Some(slot) = outputs.get_mut(&crtc) {
							slot.mailbox.clear_in_flight();
						}
						let _ = ack.send(Ok(()));
					}
					Command::EnableOutput {
						crtc,
						mode,
						rect,
						ack,
					} => {
						let res = if let Some(slot) = outputs.get_mut(&crtc) {
							let res = slot.atomic.enable(&card, &mode, &rect);
							if res.is_ok() {
								slot.powered = true;
							}
							res
						} else {
							Err(io::Error::new(
								io::ErrorKind::NotFound,
								"unknown CRTC for enable_output",
							))
						};
						let _ = ack.send(res);
					}
					Command::DisableOutput { crtc, ack } => {
						let res = if let Some(mut slot) = outputs.remove(&crtc) {
							slot.powered = false;
							slot.mailbox.clear_in_flight();
							let res = slot.atomic.disable(&card);
							if res.is_err() {
								slot.atomic.destroy_mode_blob(&card);
							}
							res
						} else {
							Ok(())
						};
						let _ = ack.send(res);
					}
					Command::SetPower {
						crtc,
						active: power_on,
						ack,
					} => {
						let res = if let Some(slot) = outputs.get_mut(&crtc) {
							let res = slot.atomic.set_active(&card, power_on);
							if res.is_ok() {
								slot.powered = power_on;
								if !power_on {
									slot.mailbox.clear_in_flight();
								}
							}
							res
						} else {
							Err(io::Error::new(
								io::ErrorKind::NotFound,
								"unknown CRTC for set_power",
							))
						};
						let _ = ack.send(res);
					}
					Command::CommitColor { op, ack } => {
						let res = apply_color_op(&card, op);
						let _ = ack.send(res);
					}
					Command::TestPlane { crtc, rect, ack } => {
						let res = if let Some(slot) = outputs.get(&crtc) {
							slot.atomic.test_plane(&card, &rect)
						} else {
							Err(io::Error::new(
								io::ErrorKind::NotFound,
								"unknown CRTC for test_plane",
							))
						};
						let _ = ack.send(res);
					}
					Command::SubmitPrimary { crtc, commit } => {
						if let Some(slot) = outputs.get_mut(&crtc) {
							slot.mailbox.submit_primary(commit);
						}
					}
					Command::SubmitCursor {
						crtc,
						cursor_seq,
						update,
					} => {
						if let Some(slot) = outputs.get_mut(&crtc) {
							slot.mailbox.submit_cursor(cursor_seq, update);
						}
					}
					Command::ClearCursor { crtc } => {
						if let Some(slot) = outputs.get_mut(&crtc) {
							slot.mailbox.clear_cursor();
						}
					}
					Command::ClearInFlight { crtc } => {
						if let Some(slot) = outputs.get_mut(&crtc) {
							slot.mailbox.clear_in_flight();
						}
					}
					Command::Shutdown => {
						running = false;
						break;
					}
				}
			}
		}

		if !running {
			break;
		}

		if drm_ready {
			let now = Instant::now();
			match card.receive_events() {
				Ok(events) => {
					for event in events {
						if let Event::PageFlip(flip) = event {
							let crtc = flip.crtc;
							if let Some(slot) = outputs.get_mut(&crtc) {
								let (seq, cursor_seq) = slot.mailbox.on_page_flip();
								emit_event(
									&evt_tx,
									&evt_wake_wr,
									KmsEvent::Flipped {
										crtc,
										generation: slot.generation,
										seq,
										cursor_seq,
										frame: flip.frame,
										duration: flip.duration,
									},
								);
								if active {
									flush_slot(&card, crtc, slot, now, &evt_tx, &evt_wake_wr);
								}
							}
						}
					}
				}
				Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
				Err(err) => {
					emit_event(
						&evt_tx,
						&evt_wake_wr,
						KmsEvent::DeviceLost(format!("DRM receive_events failed: {err}")),
					);
					break;
				}
			}
		}

		if active {
			let now = Instant::now();
			for (&crtc, slot) in &mut outputs {
				flush_slot(&card, crtc, slot, now, &evt_tx, &evt_wake_wr);
			}
		}
	}
}

fn apply_color_op(card: &Card, op: RawColorOp) -> io::Result<()> {
	match op {
		RawColorOp::Commit {
			flags,
			connector,
			max_bpc,
			colorspace,
			hdr_metadata,
		} => {
			let mut req = AtomicModeReq::new();
			if let Some((prop, value)) = max_bpc {
				req.add_property(connector, prop, property::Value::UnsignedRange(value));
			}
			if let Some((prop, value)) = colorspace {
				req.add_property(connector, prop, property::Value::Unknown(value));
			}
			if let Some((prop, blob_id)) = hdr_metadata {
				req.add_property(connector, prop, property::Value::Blob(blob_id));
			}
			card.atomic_commit(flags, req)
		}
	}
}

fn flush_slot(
	card: &Card,
	crtc: crtc::Handle,
	slot: &mut OutputSlot,
	now: Instant,
	evt_tx: &Sender<KmsEvent>,
	evt_wake_wr: &OwnedFd,
) {
	if !slot.powered {
		return;
	}
	if slot.mailbox.retry_after.is_some_and(|after| now < after) {
		return;
	}
	let Some(action) = slot.mailbox.next_action() else {
		slot.mailbox.retry_pending = false;
		slot.mailbox.retry_after = None;
		return;
	};
	let generation = slot.generation;
	match action {
		FlushAction::Primary { commit, cursor } => {
			let cursor_seq = cursor.map(|(seq, _)| seq);
			let cursor_update = cursor.as_ref().map(|(_, update)| update);
			match slot
				.atomic
				.flip_with_cursor(card, &commit.rect, cursor_update)
			{
				Ok(()) => {
					slot.mailbox.mark_primary_submitted(commit.seq, cursor_seq);
				}
				Err(err) if is_busy(&err) => {
					slot.mailbox.on_ebusy(now);
				}
				Err(err) => {
					if let Some(cs) = cursor_seq {
						match slot.atomic.flip_with_cursor(card, &commit.rect, None) {
							Ok(()) => {
								slot.mailbox.on_cursor_failed();
								slot.mailbox.mark_primary_submitted(commit.seq, None);
								emit_event(
									evt_tx,
									evt_wake_wr,
									KmsEvent::CursorFailed {
										crtc,
										generation,
										cursor_seq: cs,
										error: err.to_string(),
									},
								);
								return;
							}
							Err(primary_err) if is_busy(&primary_err) => {
								slot.mailbox.on_ebusy(now);
								return;
							}
							Err(primary_err) => {
								slot.mailbox.on_primary_failed();
								emit_event(
									evt_tx,
									evt_wake_wr,
									KmsEvent::PrimaryFailed {
										crtc,
										generation,
										seq: commit.seq,
										error: primary_err.to_string(),
									},
								);
								return;
							}
						}
					}
					slot.mailbox.on_primary_failed();
					emit_event(
						evt_tx,
						evt_wake_wr,
						KmsEvent::PrimaryFailed {
							crtc,
							generation,
							seq: commit.seq,
							error: err.to_string(),
						},
					);
				}
			}
		}
		FlushAction::Cursor { cursor_seq, update } => {
			match slot
				.atomic
				.set_cursor(card, update.rect.as_ref(), update.hotspot)
			{
				Ok(()) => {
					slot.mailbox.mark_cursor_submitted();
					emit_event(
						evt_tx,
						evt_wake_wr,
						KmsEvent::CursorCommitted {
							crtc,
							generation,
							cursor_seq,
						},
					);
				}
				Err(err) if is_busy(&err) => {
					if !slot.mailbox.on_cursor_ebusy(now) {
						emit_event(
							evt_tx,
							evt_wake_wr,
							KmsEvent::CursorFailed {
								crtc,
								generation,
								cursor_seq,
								error: format!(
									"cursor plane busy after {MAX_CURSOR_EBUSY_RETRIES} retries: {err}"
								),
							},
						);
					}
				}
				Err(err) => {
					slot.mailbox.on_cursor_failed();
					emit_event(
						evt_tx,
						evt_wake_wr,
						KmsEvent::CursorFailed {
							crtc,
							generation,
							cursor_seq,
							error: err.to_string(),
						},
					);
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::{CrtcMailbox, FlushAction, MAX_CURSOR_EBUSY_RETRIES, PrimaryCommit};
	use crate::kms::plane::{CursorPlaneUpdate, PlaneRect};
	use drm::control::framebuffer;
	use std::num::NonZeroU32;
	use std::time::Instant;

	fn sample_rect() -> PlaneRect {
		let fb = framebuffer::Handle::from(NonZeroU32::MIN);
		PlaneRect::full(fb, (1920, 1080))
	}

	fn sample_cursor(hotspot: (i32, i32)) -> CursorPlaneUpdate {
		CursorPlaneUpdate {
			rect: Some(sample_rect()),
			hotspot,
		}
	}

	#[test]
	fn test_kms_thread_mailbox_bundles_cursor_with_primary() {
		let mut mailbox = CrtcMailbox::default();
		let commit = PrimaryCommit {
			seq: 7,
			rect: sample_rect(),
		};
		let cursor = sample_cursor((4, 8));
		mailbox.submit_primary(commit);
		mailbox.submit_cursor(3, cursor);

		assert_eq!(
			mailbox.next_action(),
			Some(FlushAction::Primary {
				commit,
				cursor: Some((3, cursor)),
			})
		);

		mailbox.mark_primary_submitted(7, Some(3));
		assert!(mailbox.in_flight);
		assert_eq!(mailbox.in_flight_seq, Some(7));
		assert_eq!(mailbox.in_flight_cursor_seq, Some(3));
		assert!(mailbox.pending_primary.is_empty());
		assert_eq!(mailbox.pending_cursor, None);
	}

	#[test]
	fn test_kms_thread_mailbox_preserves_fifo_primaries_on_ebusy() {
		let mut mailbox = CrtcMailbox::default();
		let first = PrimaryCommit {
			seq: 1,
			rect: sample_rect(),
		};
		let second = PrimaryCommit {
			seq: 2,
			rect: sample_rect(),
		};
		mailbox.submit_primary(first);
		mailbox.on_ebusy(Instant::now());
		mailbox.submit_primary(second);

		assert!(mailbox.retry_pending);
		assert_eq!(
			mailbox.next_action(),
			Some(FlushAction::Primary {
				commit: first,
				cursor: None,
			})
		);
		mailbox.mark_primary_submitted(1, None);
		assert_eq!(mailbox.next_action(), None);
		assert_eq!(mailbox.on_page_flip(), (Some(1), None));
		assert_eq!(
			mailbox.next_action(),
			Some(FlushAction::Primary {
				commit: second,
				cursor: None,
			})
		);
	}

	#[test]
	fn test_kms_thread_mailbox_coalesces_cursor_latest_wins() {
		let mut mailbox = CrtcMailbox::default();
		let first = sample_cursor((1, 2));
		let second = sample_cursor((9, 10));
		mailbox.submit_cursor(1, first);
		mailbox.submit_cursor(2, second);

		assert_eq!(
			mailbox.next_action(),
			Some(FlushAction::Cursor {
				cursor_seq: 2,
				update: second,
			})
		);

		mailbox.mark_cursor_submitted();
		assert_eq!(mailbox.next_action(), None);
	}

	#[test]
	fn test_kms_thread_mailbox_waits_for_flip_while_in_flight() {
		let mut mailbox = CrtcMailbox::default();
		let first = PrimaryCommit {
			seq: 1,
			rect: sample_rect(),
		};
		let second = PrimaryCommit {
			seq: 2,
			rect: sample_rect(),
		};
		mailbox.submit_primary(first);
		mailbox.mark_primary_submitted(1, None);
		mailbox.submit_primary(second);
		mailbox.submit_cursor(5, sample_cursor((0, 0)));

		assert_eq!(mailbox.next_action(), None);

		let (seq, cursor_seq) = mailbox.on_page_flip();
		assert_eq!(seq, Some(1));
		assert_eq!(cursor_seq, None);
		assert!(!mailbox.in_flight);
		assert!(matches!(
			mailbox.next_action(),
			Some(FlushAction::Primary { commit, cursor: Some((5, _)) }) if commit == second
		));
	}

	#[test]
	fn test_kms_thread_mailbox_keeps_pending_on_ebusy() {
		let mut mailbox = CrtcMailbox::default();
		let commit = PrimaryCommit {
			seq: 4,
			rect: sample_rect(),
		};
		mailbox.submit_primary(commit);
		mailbox.on_ebusy(Instant::now());

		assert!(mailbox.retry_pending);
		assert_eq!(
			mailbox.next_action(),
			Some(FlushAction::Primary {
				commit,
				cursor: None,
			})
		);
	}

	#[test]
	fn test_kms_thread_mailbox_clear_in_flight_drops_pending_commits() {
		let mut mailbox = CrtcMailbox::default();
		let first = PrimaryCommit {
			seq: 1,
			rect: sample_rect(),
		};
		let second = PrimaryCommit {
			seq: 2,
			rect: sample_rect(),
		};
		mailbox.submit_primary(first);
		mailbox.mark_primary_submitted(1, None);
		mailbox.submit_primary(second);
		mailbox.submit_cursor(9, sample_cursor((2, 3)));
		mailbox.on_ebusy(Instant::now());

		mailbox.clear_in_flight();

		assert!(!mailbox.in_flight);
		assert_eq!(mailbox.in_flight_seq, None);
		assert_eq!(mailbox.in_flight_cursor_seq, None);
		assert!(mailbox.pending_primary.is_empty());
		assert_eq!(mailbox.pending_cursor, None);
		assert!(!mailbox.retry_pending);
		assert_eq!(mailbox.next_action(), None);
	}

	#[test]
	fn test_kms_thread_mailbox_clear_cursor_resets_retry_when_no_primary() {
		let mut mailbox = CrtcMailbox::default();
		mailbox.submit_cursor(1, sample_cursor((0, 0)));
		mailbox.on_ebusy(Instant::now());
		assert!(mailbox.retry_pending);
		assert!(mailbox.retry_after.is_some());

		mailbox.clear_cursor();
		assert_eq!(mailbox.pending_cursor, None);
		assert!(!mailbox.retry_pending);
		assert!(mailbox.retry_after.is_none());
		assert_eq!(mailbox.next_action(), None);
	}

	#[test]
	fn test_kms_thread_mailbox_cursor_ebusy_caps_retries() {
		let mut mailbox = CrtcMailbox::default();
		let now = Instant::now();
		mailbox.submit_cursor(1, sample_cursor((2, 4)));

		for _ in 0..MAX_CURSOR_EBUSY_RETRIES - 1 {
			assert!(mailbox.on_cursor_ebusy(now));
			assert!(mailbox.retry_pending);
			assert!(mailbox.retry_after.is_some());
			assert!(mailbox.pending_cursor.is_some());
		}

		assert!(!mailbox.on_cursor_ebusy(now));
		assert!(!mailbox.retry_pending);
		assert!(mailbox.retry_after.is_none());
		assert_eq!(mailbox.pending_cursor, None);
		assert_eq!(mailbox.next_action(), None);
	}
}
