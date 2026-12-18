// SPDX-License-Identifier: GPL-3.0-only

//! Connects to a qemu-dbus-webrtc server and sends it IPP printers, to try the `ipp` channel
//! without the session's window: those given by address, or else every one DNS-SD finds on
//! the network (the fake server plugs each one and asks it for its attributes).
//!
//! `cargo run --example printers -- ws://127.0.0.1:8091/ws [address...]`

use std::sync::{Arc, Mutex};
use std::time::Duration;

use log::{error, info};
use qdwc_core::ipp::{Discovery, IppEvents, IppSystem, Printer};

struct All(
    Option<Arc<Discovery>>,
    Vec<Printer>,
    Mutex<Option<IppEvents>>,
);

impl IppSystem for All {
    fn start(&self, events: IppEvents) -> Box<dyn Send> {
        // Leaves discovery a moment to find them.
        let discovery = self.0.clone();
        let added = self.1.clone();
        let sending = events.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(5));
            let found = discovery.map(|d| d.printers()).unwrap_or_default();
            for (id, printer) in (1..).zip(found.into_iter().chain(added)) {
                info!("sending {:?}", printer.name);
                sending.plugged(id, printer);
            }
        });
        *self.2.lock().unwrap() = Some(events);
        Box::new(())
    }

    fn added(&self, id: u32, error: Option<&str>) {
        info!("printer {id} added: {error:?}");
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let mut args = std::env::args().skip(1);
    let url = args
        .next()
        .unwrap_or_else(|| "ws://127.0.0.1:8091/ws".into());
    // Printers out of DNS-SD's reach, by address, as the session's menu adds them.
    let client = qdwc_core::ipp::http::client()?;
    let mut added = Vec::new();
    let addresses: Vec<String> = args.collect();
    for address in &addresses {
        match qdwc_core::ipp::http::find(&client, address).await {
            Ok(printer) => {
                info!(
                    "{address}: {:?} at {}, scanner {:?}",
                    printer.name, printer.uri, printer.scanner
                );
                added.push(printer);
            }
            Err(e) => error!("{e:#}"),
        }
    }
    // DNS-SD only without addresses: the printers given are the only ones to reach.
    let discovery = if addresses.is_empty() {
        Some(Arc::new(Discovery::start(Arc::new(|| {}))?))
    } else {
        None
    };
    let mut session = qdwc_core::signalling::connect_with(
        &url,
        &[],
        &[],
        &[],
        None,
        qdwc_core::signalling::Redirected {
            printers: Some(Arc::new(All(discovery, added, Mutex::new(None)))),
            ..Default::default()
        },
    )
    .await?;
    match (&mut session.signalling).await {
        Ok(Ok(())) => info!("session ended"),
        Ok(Err(e)) => error!("session failed: {e:#}"),
        Err(e) => error!("signalling task: {e}"),
    }
    Ok(())
}
