// SPDX-License-Identifier: GPL-3.0-only

//! The network's printers in the guest, as a computer of this network would find them: the
//! server shows each one there as an IPP-over-USB printer, which the user installs in the guest
//! as for a printer plugged in (see `qdwc_core::ipp`).
//!
//! The user chooses them in the session's devices menu, for this session or always (remembered
//! by printer in `HKCU\Software\Ameleo\qdwc\Printers`): a printer chosen always goes to the
//! guest at each connection, as soon as it is found.
//!
//! DNS-SD finds only the printers of this machine's own network: the user adds the others by
//! their address, remembered (by IPP URI, in `HKCU\Software\Ameleo\qdwc\PrinterAddresses`) and
//! asked again at each start.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};

use log::{info, warn};
use qdwc_core::ipp::{Discovery, IppEvents, IppSystem, Printer, http};

const KIND: &str = "Printers";
const ADDRESSES: &str = "PrinterAddresses";

/// The client's printers for the guest.
pub struct WindowsPrinters(Arc<Shared>);

struct Shared {
    /// While the printers are on.
    discovery: Mutex<Option<Discovery>>,
    /// The printers added by address that answered, by URI.
    added: Mutex<BTreeMap<String, Printer>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// While a session takes printers: where they go.
    events: Option<IppEvents>,
    /// The printers sent to the guest, by id.
    plugged: BTreeMap<u32, Printer>,
    next_id: u32,
    /// Whether the settings let printers go to the guest.
    enabled: bool,
}

impl WindowsPrinters {
    /// The client's printers, none looked for until [`Self::set_enabled`] turns them on.
    pub fn new() -> Self {
        Self(Arc::new(Shared {
            discovery: Mutex::default(),
            added: Mutex::default(),
            state: Mutex::default(),
        }))
    }

    /// Turns the printers on as the settings say: looked for on the network (DNS-SD, and those
    /// added by address), those chosen always sent to the guest. Or off: none looked for, all
    /// taken out of the guest.
    pub fn set_enabled(&self, on: bool) {
        let shared = &self.0;
        if !on {
            let unplugged: Vec<u32> = {
                let mut state = shared.state.lock().unwrap();
                state.enabled = false;
                let ids: Vec<u32> = state.plugged.keys().copied().collect();
                for id in &ids {
                    state.plugged.remove(id);
                    if let Some(events) = &state.events {
                        events.unplugged(*id);
                    }
                }
                ids
            };
            if !unplugged.is_empty() {
                info!(
                    "printers: turned off, {} taken out of the guest",
                    unplugged.len()
                );
            }
            // Dropped out of the lock: the discovery's thread may be waiting for it.
            let discovery = shared.discovery.lock().unwrap().take();
            drop(discovery);
            shared.added.lock().unwrap().clear();
            return;
        }
        {
            let mut state = shared.state.lock().unwrap();
            if state.enabled {
                return;
            }
            state.enabled = true;
        }
        let weak: Weak<Shared> = Arc::downgrade(shared);
        let changed = Arc::new(move || {
            if let Some(shared) = weak.upgrade() {
                shared.plug_remembered();
            }
        });
        match Discovery::start(changed) {
            Ok(discovery) => *shared.discovery.lock().unwrap() = Some(discovery),
            Err(e) => warn!("printers: no discovery: {e:#}"),
        }
        for (uri, name) in crate::remembered::list(ADDRESSES) {
            let weak = Arc::downgrade(shared);
            find(uri.clone(), move |found| match found {
                Ok(printer) => {
                    if let Some(shared) = weak.upgrade()
                        && shared.state.lock().unwrap().enabled
                    {
                        shared.added.lock().unwrap().insert(uri, printer);
                        shared.plug_remembered();
                    }
                }
                Err(e) => info!("printers: {name:?} added by address did not answer: {e:#}"),
            });
        }
        shared.plug_remembered();
    }

    /// The printers found on the network, and those added by address.
    pub fn found(&self) -> Vec<Printer> {
        self.0.found()
    }

    /// The printers added by address, by URI, with their names, answering or not.
    pub fn added(&self) -> Vec<(String, String)> {
        crate::remembered::list(ADDRESSES)
    }

    /// Looks for the printer at `address` (as the user typed it), then, once it answered,
    /// remembers it and sends it to the guest; `done` is told how it went, from another thread.
    pub fn add(&self, address: &str, done: impl FnOnce(Result<Printer, String>) + Send + 'static) {
        let weak = Arc::downgrade(&self.0);
        find(address.to_owned(), move |found| {
            let found = found.map_err(|e| format!("{e:#}"));
            if let (Ok(printer), Some(shared)) = (&found, weak.upgrade()) {
                info!("printers: {:?} added at {}", printer.name, printer.uri);
                crate::remembered::set(ADDRESSES, &printer.uri, &printer.name, true);
                shared
                    .added
                    .lock()
                    .unwrap()
                    .insert(printer.uri.clone(), printer.clone());
                let mut state = shared.state.lock().unwrap();
                if !state.plugged.values().any(|p| p.key() == printer.key()) {
                    state.plug(printer);
                }
            }
            done(found);
        });
    }

    /// Forgets the printer added at `uri`, taken out of the guest if it is there.
    pub fn forget(&self, uri: &str) {
        crate::remembered::set(ADDRESSES, uri, "", false);
        self.0.added.lock().unwrap().remove(uri);
        let plugged: Vec<u32> = self
            .plugged()
            .into_iter()
            .filter(|(_, p)| p.uri == uri)
            .map(|(id, _)| id)
            .collect();
        for id in plugged {
            self.unplug(id);
        }
    }

    /// Whether a session takes printers now.
    pub fn in_session(&self) -> bool {
        self.0.state.lock().unwrap().events.is_some()
    }

    /// The printers sent to the guest, with their ids.
    pub fn plugged(&self) -> Vec<(u32, Printer)> {
        self.0
            .state
            .lock()
            .unwrap()
            .plugged
            .iter()
            .map(|(id, p)| (*id, p.clone()))
            .collect()
    }

    /// Sends `printer` to the guest, for this session.
    pub fn plug(&self, printer: &Printer) {
        self.0.state.lock().unwrap().plug(printer);
    }

    /// Takes the printer `id` out of the guest.
    pub fn unplug(&self, id: u32) {
        let mut state = self.0.state.lock().unwrap();
        if state.plugged.remove(&id).is_some()
            && let Some(events) = &state.events
        {
            events.unplugged(id);
        }
    }

    /// Sends the printers chosen always to the guest, those found and not there yet.
    pub fn plug_remembered(&self) {
        self.0.plug_remembered();
    }
}

impl Shared {
    fn found(&self) -> Vec<Printer> {
        let discovery = self.discovery.lock().unwrap();
        let mut found = discovery
            .as_ref()
            .map(Discovery::printers)
            .unwrap_or_default();
        for printer in self.added.lock().unwrap().values() {
            if !found.iter().any(|f| f.key() == printer.key()) {
                let mut printer = printer.clone();
                // Asked on its host when it was added; else as DNS-SD found it, if it did.
                if printer.scanner.is_none() {
                    printer.scanner = discovery.as_ref().and_then(|d| d.scanner_of(&printer));
                }
                found.push(printer);
            }
        }
        found.sort_by(|a, b| a.name.cmp(&b.name));
        found
    }

    fn plug_remembered(&self) {
        let remembered = always::list();
        if remembered.is_empty() {
            return;
        }
        let found = self.found();
        let mut state = self.state.lock().unwrap();
        if state.events.is_none() {
            return;
        }
        for printer in found {
            if always::contains(&remembered, &printer)
                && !state.plugged.values().any(|p| p.key() == printer.key())
            {
                state.plug(&printer);
            }
        }
    }
}

impl State {
    fn plug(&mut self, printer: &Printer) {
        let Some(events) = self.events.as_ref().filter(|_| self.enabled) else {
            return;
        };
        self.next_id += 1;
        let id = self.next_id;
        info!("printers: {:?} chosen for the guest", printer.name);
        events.plugged(id, printer.clone());
        self.plugged.insert(id, printer.clone());
    }
}

impl IppSystem for WindowsPrinters {
    fn start(&self, events: IppEvents) -> Box<dyn Send> {
        self.0.state.lock().unwrap().events = Some(events);
        self.0.plug_remembered();
        Box::new(Stop(self.0.clone()))
    }

    fn added(&self, id: u32, error: Option<&str>) {
        if let Some(error) = error {
            let mut state = self.0.state.lock().unwrap();
            if let Some(printer) = state.plugged.remove(&id) {
                warn!("printers: {:?} is not in the guest: {error}", printer.name);
            }
        }
    }
}

/// Asks `address` who it is, on a thread of its own, then tells `done` there.
fn find(address: String, done: impl FnOnce(anyhow::Result<Printer>) + Send + 'static) {
    let spawned = std::thread::Builder::new()
        .name("ipp-address".into())
        .spawn(move || {
            let found = (|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let client = http::client()?;
                runtime.block_on(http::find(&client, &address))
            })();
            done(found);
        });
    if let Err(e) = spawned {
        warn!("printers: no thread to look for a printer: {e}");
    }
}

/// Ends the session's printers when dropped.
struct Stop(Arc<Shared>);

impl Drop for Stop {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.events = None;
        state.plugged.clear();
    }
}

/// The printers sent to the guest always, as the user chose: one value per printer, named by its
/// key (`Printer::key`, its uuid most often), its data the printer's name.
pub mod always {
    use qdwc_core::ipp::Printer;

    /// The printers' keys, with their names.
    pub fn list() -> Vec<(String, String)> {
        crate::remembered::list(super::KIND)
    }

    /// Remembers the printer, or forgets it.
    pub fn set(key: &str, name: &str, on: bool) {
        crate::remembered::set(super::KIND, key, name, on);
    }

    /// Whether `printer` goes always.
    pub fn contains(remembered: &[(String, String)], printer: &Printer) -> bool {
        remembered.iter().any(|(key, _)| key == printer.key())
    }
}
