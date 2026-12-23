//! Read the shared motion and material preferences without file I/O on the render path.
mod bus;
use meniscus_core::{appearance::AppearanceSnapshot, policy::PreferenceOverlay, theme::Color};
use rustix::{
	event::{PollFd, PollFlags, poll},
	fs::inotify::{self, CreateFlags, WatchFlags},
};
use serde::Deserialize;
use std::{
	env,
	fs::OpenOptions,
	io::{self, Read},
	mem::MaybeUninit,
	os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, net::UnixStream},
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicU8, Ordering},
	},
};

#[derive(Default, Deserialize)]
#[serde(default)]
struct Shell {
	appearance: Appearance,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct Appearance {
	accent: Option<Color>,
	high_contrast: bool,
	reduced_motion: bool,
	reduced_transparency: bool,
	power_saver: bool,
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Policy {
	high_contrast: Option<bool>,
	reduced_motion: Option<bool>,
	reduced_transparency: Option<bool>,
	power_saver: Option<bool>,
}

fn read<T: serde::de::DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
	let file = match OpenOptions::new()
		.read(true)
		.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
		.open(path)
	{
		Ok(file) => file,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
		Err(e) => return Err(e),
	};
	const LIMIT: u64 = 1024 * 1024;
	if !file.metadata()?.is_file() {
		return Err(io::ErrorKind::InvalidInput.into());
	}
	let mut bytes = Vec::new();
	file.take(LIMIT + 1).read_to_end(&mut bytes)?;
	if bytes.len() as u64 > LIMIT {
		return Err(io::ErrorKind::InvalidData.into());
	}
	Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Default)]
struct Settings {
	shell: Shell,
	policy: Policy,
	overlay: PreferenceOverlay,
	session: Option<bool>,
}
impl Settings {
	fn refresh(&mut self, paths: &[PathBuf; 3]) -> AppearanceSnapshot {
		if let Ok(local) = read(&paths[0]) {
			self.shell = local;
		} else {
			eprintln!("Cannot read RShell appearance settings. Keeping the last valid settings.");
		}
		if let Ok(policy) = read(&paths[1]) {
			self.policy = policy;
		} else {
			eprintln!("Cannot read Meniscus policy. Keeping the last valid policy.");
		}
		if let Ok(overlay) = read(&paths[2]) {
			self.overlay = overlay;
		} else {
			eprintln!("Cannot read Meniscus overlay. Keeping the last valid overlay.");
		}
		let a = &self.shell.appearance;
		AppearanceSnapshot {
			generation: 1,
			accent: a.accent,
			reduced_motion: self
				.policy
				.reduced_motion
				.or(self.session)
				.or(self.overlay.reduced_motion)
				.unwrap_or(a.reduced_motion),
			high_contrast: self
				.policy
				.high_contrast
				.or(self.overlay.high_contrast)
				.unwrap_or(a.high_contrast),
			reduced_transparency: self
				.policy
				.reduced_transparency
				.or(self.overlay.reduced_transparency)
				.unwrap_or(a.reduced_transparency),
			power_saver: self.policy.power_saver.unwrap_or(a.power_saver),
			..Default::default()
		}
	}
}

fn flags(snapshot: AppearanceSnapshot) -> u8 {
	u8::from(snapshot.reduced_transparency)
		| (u8::from(snapshot.power_saver) << 1)
		| (u8::from(snapshot.high_contrast) << 2)
}

// Watch directory entries so atomic replacement and first-time creation both
// work. Install the next watches before loading the files to avoid lost edits.
fn monitor(
	mut current: AppearanceSnapshot,
	paths: [PathBuf; 3],
	mut settings: Settings,
	value: Arc<AtomicBool>,
	effects: Arc<AtomicU8>,
	mut stop: UnixStream,
) -> io::Result<()> {
	let publisher = bus::start(current)
		.map_err(|e| eprintln!("Cannot start appearance publisher: {e}"))
		.ok();
	loop {
		let fd = inotify::init(CreateFlags::CLOEXEC)?;
		let mut names = Vec::new();
		let mask = WatchFlags::CREATE
			| WatchFlags::CLOSE_WRITE
			| WatchFlags::MOVED_TO
			| WatchFlags::MOVED_FROM
			| WatchFlags::DELETE
			| WatchFlags::DELETE_SELF
			| WatchFlags::MOVE_SELF;
		// NixOS can replace the static tree while policy.json stays a symlink.
		for path in paths
			.iter()
			.map(PathBuf::as_path)
			.chain([Path::new("/etc/static")])
		{
			for child in path.ancestors() {
				if let (Some(parent), Some(name)) = (child.parent(), child.file_name())
					&& let Ok(wd) = inotify::add_watch(&fd, parent, mask)
				{
					names.push((wd, name.as_bytes()));
				}
			}
		}
		let mut snapshot = settings.refresh(&paths);
		snapshot.generation = current.generation;
		value.store(snapshot.reduced_motion, Ordering::Relaxed);
		if snapshot != current {
			snapshot.generation = current
				.generation
				.checked_add(1)
				.ok_or_else(|| io::Error::other("appearance generation exhausted"))?;
			current = snapshot;
			if let Some(tx) = &publisher {
				let _ = tx.force_send(current);
			}
		}
		let next = flags(snapshot);
		if effects.swap(next, Ordering::Release) != next {
			use std::io::Write;
			if let Err(e) = stop.write_all(&[1])
				&& e.kind() != io::ErrorKind::WouldBlock
			{
				return Err(e);
			}
		}
		if names.is_empty() {
			return Err(io::Error::other("no readable settings directories"));
		}
		let mut buf = [MaybeUninit::uninit(); 4096];
		let mut reader = inotify::Reader::new(&fd, &mut buf);
		loop {
			let mut fds = [
				PollFd::new(&stop, PollFlags::IN),
				PollFd::new(&fd, PollFlags::IN),
			];
			match poll(&mut fds, None) {
				Err(rustix::io::Errno::INTR) => continue,
				Err(e) => return Err(e.into()),
				Ok(_) => {}
			}
			if !fds[0].revents().is_empty() {
				return Ok(());
			}
			let mut changed = false;
			loop {
				let event = reader.next()?;
				if event
					.file_name()
					.is_none_or(|n| names.contains(&(event.wd(), n.to_bytes())))
				{
					changed = true;
					break;
				}
				if reader.is_buffer_empty() {
					break;
				}
			}
			if changed {
				break;
			}
		}
	}
}

pub fn start(value: Arc<AtomicBool>, effects: Arc<AtomicU8>) -> Option<UnixStream> {
	let dir = env::var_os("XDG_CONFIG_HOME")
		.map(PathBuf::from)
		.or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))
		.unwrap_or_else(|| PathBuf::from("/tmp"));
	let paths = [
		dir.join("rshell/shell.json"),
		PathBuf::from("/etc/meniscus/policy.json"),
		dir.join("meniscus/overlay.json"),
	];
	let session = match env::var("RCOMP_REDUCED_MOTION").as_deref() {
		Ok("1") => Some(true),
		Ok("0") => Some(false),
		_ => None,
	};
	let mut settings = Settings {
		session,
		..Default::default()
	};
	let initial = settings.refresh(&paths);
	value.store(initial.reduced_motion, Ordering::Relaxed);
	effects.store(flags(initial), Ordering::Release);
	let (owner, stop) = UnixStream::pair()
		.map_err(|e| eprintln!("Cannot monitor appearance preferences: {e}"))
		.ok()?;
	stop.set_nonblocking(true).ok()?;
	std::thread::Builder::new()
		.name("preferences".into())
		.spawn(move || {
			if let Err(err) = monitor(initial, paths, settings, value, effects, stop) {
				eprintln!("Appearance preference updates stopped: {err}");
			}
		})
		.map_err(|e| eprintln!("Cannot start preference updates: {e}"))
		.ok()?;
	Some(owner)
}

#[test]
fn test_preferences_precedence_and_invalid_updates() -> io::Result<()> {
	use std::fs;
	let root = env::temp_dir().join(format!("rcomp-preferences-{}", std::process::id()));
	fs::create_dir(&root)?;
	let paths = [
		root.join("shell.json"),
		root.join("policy.json"),
		root.join("overlay.json"),
	];
	let [local, policy, overlay] = &paths;
	let mut settings = Settings::default();
	assert!(!settings.refresh(&paths).reduced_motion);
	fs::write(
		local,
		r#"{"appearance":{"reduced_motion":true,"high_contrast":false},"shell":{}}"#,
	)?;
	assert!(settings.refresh(&paths).reduced_motion);
	fs::write(local, r#"{"appearance":{"reduced_motion":"false"}}"#)?;
	assert!(settings.refresh(&paths).reduced_motion);
	settings.session = Some(false);
	assert!(!settings.refresh(&paths).reduced_motion);
	fs::write(policy, r#"{"reducedMotion":true,"future":1}"#)?;
	assert!(settings.refresh(&paths).reduced_motion);
	fs::write(policy, "{")?;
	assert!(settings.refresh(&paths).reduced_motion);
	fs::remove_file(policy)?;
	assert!(!settings.refresh(&paths).reduced_motion);
	settings.session = None;
	assert!(settings.refresh(&paths).reduced_motion);
	fs::remove_file(local)?;
	assert!(!settings.refresh(&paths).reduced_motion);
	fs::write(
		overlay,
		r#"{"highContrast":true,"reducedTransparency":true}"#,
	)?;
	fs::write(policy, r#"{"highContrast":false}"#)?;
	let snapshot = settings.refresh(&paths);
	assert!(!snapshot.high_contrast && snapshot.reduced_transparency);
	fs::remove_file(policy)?;
	assert!(settings.refresh(&paths).high_contrast);
	fs::remove_file(overlay)?;
	fs::remove_dir(root)
}
