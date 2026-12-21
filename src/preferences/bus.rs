//! Publish complete snapshots on the standalone session bus.
use async_channel::{Receiver, Sender};
use async_io::Timer;
use futures_lite::future;
use meniscus_core::appearance::{APPEARANCE_INTERFACE, APPEARANCE_PATH, AppearanceSnapshot};
use std::time::Duration;
use zbus::{connection::Builder, fdo::RequestNameFlags, object_server::SignalEmitter};

struct Appearance(String);

#[zbus::interface(name = "org.meniscus.Appearance1")]
impl Appearance {
	fn get_snapshot(&self) -> &str {
		&self.0
	}

	#[zbus(signal)]
	async fn changed(emitter: &SignalEmitter<'_>, snapshot: &str) -> zbus::Result<()>;
}

pub(super) fn start(initial: AppearanceSnapshot) -> std::io::Result<Sender<AppearanceSnapshot>> {
	let (tx, rx) = async_channel::bounded(1);
	std::thread::Builder::new()
		.name("appearance-bus".into())
		.spawn(move || {
			async_io::block_on(run(initial, rx));
		})?;
	Ok(tx)
}

const RETRY: Duration = Duration::from_millis(250);

async fn run(mut latest: AppearanceSnapshot, rx: Receiver<AppearanceSnapshot>) {
	let mut delay = RETRY;
	while !rx.is_closed() {
		if let Ok(next) = rx.try_recv() {
			latest = next;
		}
		if let Err(err) = serve(&mut latest, &rx, &mut delay).await
			&& delay == RETRY
		{
			eprintln!("Cannot publish Meniscus appearance. Will retry: {err}");
		}
		let timer = Timer::after(delay);
		futures_lite::pin!(timer);
		while let Some(next) = future::race(async { rx.recv().await.ok() }, async {
			(&mut timer).await;
			None
		})
		.await
		{
			latest = next;
		}
		delay = (delay * 2).min(Duration::from_secs(30));
	}
}

async fn serve(
	latest: &mut AppearanceSnapshot,
	rx: &Receiver<AppearanceSnapshot>,
	delay: &mut Duration,
) -> Result<(), Box<dyn std::error::Error>> {
	let bus = Builder::session()?
		.serve_at(APPEARANCE_PATH, Appearance(serde_json::to_string(latest)?))?
		.build()
		.await?;
	let object = bus
		.object_server()
		.interface::<_, Appearance>(APPEARANCE_PATH)
		.await?;
	bus.request_name_with_flags(APPEARANCE_INTERFACE, RequestNameFlags::DoNotQueue.into())
		.await?;
	*delay = RETRY;
	while let Some(next) = future::race(async { rx.recv().await.ok() }, async {
		bus.closed().await;
		None
	})
	.await
	{
		*latest = next;
		let json = serde_json::to_string(latest)?;
		object.get_mut().await.0.clone_from(&json);
		Appearance::changed(object.signal_emitter(), &json).await?;
	}
	Ok(())
}
