// SPDX-License-Identifier: GPL-3.0-only

//! The network's IPP printers, as a computer of this network finds them: DNS-SD browsing of
//! `_ipp._tcp` and `_ipps._tcp`, then each one asked who it is (Get-Printer-Attributes).
//!
//! A printer announces itself on both, most of the time: one printer by its `printer-uuid`,
//! reached by `ipps://` when it answers there.
//!
//! A printer that scans announces its scanner too, apart (eSCL, `_uscan._tcp` and
//! `_uscans._tcp`): the scanner is the printer's when their UUIDs are the same, else when they
//! are on the same host; reached by `https://` when it has it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use log::{debug, info};
use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent};

use super::{Printer, http};

const IPP: &str = "_ipp._tcp.local.";
const IPPS: &str = "_ipps._tcp.local.";
const USCAN: &str = "_uscan._tcp.local.";
const USCANS: &str = "_uscans._tcp.local.";

/// Printers asked who they are at once: a network announcing many is not asked all at once.
const IDENTIFYING: usize = 8;
/// DNS-SD services kept track of, printers' and scanners' together: far more than an office
/// has, few enough that a network announcing without end takes no more.
const MAX_SERVICES: usize = 512;

/// The printers found, while it lives.
pub struct Discovery {
    found: Arc<Mutex<Found>>,
    daemon: ServiceDaemon,
}

#[derive(Default)]
struct Found {
    /// By [`Printer::key`].
    printers: BTreeMap<String, Known>,
    /// The DNS-SD services, by full name.
    services: HashMap<String, Service>,
    /// The scanners' DNS-SD services, by full name.
    scanners: HashMap<String, Scanner>,
}

/// A scanner as DNS-SD announces it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Scanner {
    /// Its eSCL root: `http://` or `https://`, address, port and resource path.
    url: String,
    /// Its UUID, as a `urn:uuid:` URI in lower case, if it says it.
    uuid: Option<String>,
    host: Ipv4Addr,
}

/// The eSCL root of the scanner of `printer` among `scanners`: the one with its UUID, else on
/// its host; of them, the one encrypted as the printer is first (see [`http::scanner_scheme`]).
fn scanner_of<'a>(
    scanners: impl Iterator<Item = &'a Scanner> + Clone,
    printer: &Printer,
) -> Option<String> {
    let scheme = http::scanner_scheme(printer);
    let best = |found: Vec<&Scanner>| {
        found
            .into_iter()
            .min_by_key(|s| (!s.url.starts_with(scheme), s.url.clone()))
            .map(|s| s.url.clone())
    };
    let uuid = printer.uuid.to_ascii_lowercase();
    let by_uuid: Vec<&Scanner> = scanners
        .clone()
        .filter(|s| !uuid.is_empty() && s.uuid.as_deref() == Some(uuid.as_str()))
        .collect();
    if !by_uuid.is_empty() {
        return best(by_uuid);
    }
    let host = http::url_of(&printer.uri)
        .and_then(|url| reqwest::Url::parse(&url).ok())
        .and_then(|url| url.host_str().map(str::to_owned))?;
    best(scanners.filter(|s| s.host.to_string() == host).collect())
}

struct Service {
    uri: String,
    /// Its printer's key, once it told who it is.
    key: Option<String>,
}

struct Known {
    printer: Printer,
    /// The services it was found by.
    services: BTreeSet<String>,
}

impl Discovery {
    /// Starts browsing; `changed` is called, from another thread, each time a printer comes or
    /// goes.
    pub fn start(changed: Arc<dyn Fn() + Send + Sync>) -> Result<Self> {
        let daemon = ServiceDaemon::new()?;
        let browsers = [
            daemon.browse(IPP)?,
            daemon.browse(IPPS)?,
            daemon.browse(USCAN)?,
            daemon.browse(USCANS)?,
        ];
        let found: Arc<Mutex<Found>> = Arc::default();
        let shared = found.clone();
        let client = http::client()?;
        std::thread::Builder::new()
            .name("ipp-discovery".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(e) => {
                        log::warn!("IPP printers: no discovery: {e}");
                        return;
                    }
                };
                let asking = Asking {
                    client,
                    turns: Arc::new(tokio::sync::Semaphore::new(IDENTIFYING)),
                };
                runtime.block_on(futures::future::join_all(browsers.into_iter().map(
                    |events| browse(events, shared.clone(), asking.clone(), changed.clone()),
                )));
            })?;
        Ok(Self { found, daemon })
    }

    /// The printers found, by name, each with its scanner if it has one.
    pub fn printers(&self) -> Vec<Printer> {
        let found = self.found.lock().unwrap();
        let mut printers: Vec<Printer> = found
            .printers
            .values()
            .map(|known| {
                let mut printer = known.printer.clone();
                printer.scanner = scanner_of(found.scanners.values(), &printer);
                printer
            })
            .collect();
        printers.sort_by(|a, b| a.name.cmp(&b.name));
        printers
    }

    /// The eSCL root of the scanner of `printer`, found elsewhere (added by its address), if
    /// one was found on its host.
    pub fn scanner_of(&self, printer: &Printer) -> Option<String> {
        scanner_of(self.found.lock().unwrap().scanners.values(), printer)
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        // Closes the browsers: the discovery's thread ends.
        let _ = self.daemon.shutdown();
    }
}

/// How printers are asked who they are: the client, and the turns to do it (see
/// [`IDENTIFYING`]).
#[derive(Clone)]
struct Asking {
    client: http::Client,
    turns: Arc<tokio::sync::Semaphore>,
}

async fn browse(
    events: mdns_sd::Receiver<ServiceEvent>,
    found: Arc<Mutex<Found>>,
    asking: Asking,
    changed: Arc<dyn Fn() + Send + Sync>,
) {
    while let Ok(event) = events.recv_async().await {
        match event {
            ServiceEvent::ServiceResolved(service) if is_scanner(&service.ty_domain) => {
                let Some(scanner) = scanner_from(&service) else {
                    debug!("scanner {} without an IPv4 address", service.fullname);
                    continue;
                };
                let changed_now = {
                    let mut found = found.lock().unwrap();
                    if !found.scanners.contains_key(&service.fullname) && found.full() {
                        debug!("scanner {} not kept: too many services", service.fullname);
                        continue;
                    }
                    let previous = found
                        .scanners
                        .insert(service.fullname.clone(), scanner.clone());
                    previous.as_ref() != Some(&scanner)
                };
                if changed_now {
                    info!("eSCL scanner at {}", scanner.url);
                    changed();
                }
            }
            ServiceEvent::ServiceResolved(service) => {
                let Some(uri) = uri_of(&service) else {
                    debug!("IPP service {} without an IPv4 address", service.fullname);
                    continue;
                };
                let fullname = service.fullname.clone();
                let moved = {
                    let mut found = found.lock().unwrap();
                    if found.services.get(&fullname).is_some_and(|s| s.uri == uri) {
                        continue;
                    }
                    if !found.services.contains_key(&fullname) && found.full() {
                        debug!("IPP service {fullname} not kept: too many services");
                        continue;
                    }
                    let moved = found.forget(&fullname);
                    found.services.insert(
                        fullname.clone(),
                        Service {
                            uri: uri.clone(),
                            key: None,
                        },
                    );
                    moved
                };
                // Unlocked: `changed` may ask for the printers.
                if moved {
                    changed();
                }
                // The DNS-SD record's UUID, for a printer that leaves it out of its attributes.
                let uuid = service
                    .get_property_val_str("UUID")
                    .filter(|u| !u.is_empty())
                    .map(normalized_uuid);
                tokio::spawn(identify(
                    fullname,
                    uri,
                    uuid,
                    mdns_sd::instance_name_unescaped(&service.fullname),
                    asking.clone(),
                    found.clone(),
                    changed.clone(),
                ));
            }
            ServiceEvent::ServiceRemoved(_, fullname)
                if found.lock().unwrap().forget(&fullname) =>
            {
                changed();
            }
            _ => {}
        }
    }
}

fn is_scanner(ty_domain: &str) -> bool {
    ty_domain.starts_with("_uscan.") || ty_domain.starts_with("_uscans.")
}

/// The scanner a service announces: its eSCL root (the `rs` key, `eSCL` by default), its UUID.
fn scanner_from(service: &ResolvedService) -> Option<Scanner> {
    let scheme = if service.ty_domain.starts_with("_uscans.") {
        "https"
    } else {
        "http"
    };
    let host: Ipv4Addr = service.get_addresses_v4().into_iter().min()?;
    let path = service
        .get_property_val_str("rs")
        .unwrap_or("eSCL")
        .trim_matches('/');
    let uuid = service
        .get_property_val_str("UUID")
        .filter(|u| !u.is_empty())
        .map(normalized_uuid);
    Some(Scanner {
        url: format!("{scheme}://{host}:{}/{path}", service.port),
        uuid,
        host,
    })
}

/// A UUID as a `urn:uuid:` URI in lower case, as printers give their `printer-uuid`.
pub(super) fn normalized_uuid(uuid: &str) -> String {
    let uuid = uuid.to_ascii_lowercase();
    if uuid.starts_with("urn:uuid:") {
        uuid
    } else {
        format!("urn:uuid:{uuid}")
    }
}

/// The service's printer URI: `ipp://` or `ipps://`, its IPv4 address, port and resource path.
fn uri_of(service: &ResolvedService) -> Option<String> {
    let scheme = if service.ty_domain.starts_with("_ipps.") {
        "ipps"
    } else {
        "ipp"
    };
    let address: Ipv4Addr = service.get_addresses_v4().into_iter().min()?;
    let path = service
        .get_property_val_str("rp")
        .unwrap_or("")
        .trim_matches('/');
    Some(format!("{scheme}://{address}:{}/{path}", service.port))
}

fn secure(uri: &str) -> bool {
    uri.starts_with("ipps://")
}

async fn identify(
    fullname: String,
    uri: String,
    uuid: Option<String>,
    instance: String,
    asking: Asking,
    found: Arc<Mutex<Found>>,
    changed: Arc<dyn Fn() + Send + Sync>,
) {
    let Ok(_turn) = asking.turns.acquire().await else {
        return;
    };
    // The service may have gone, or moved, while waiting its turn.
    if !found
        .lock()
        .unwrap()
        .services
        .get(&fullname)
        .is_some_and(|s| s.uri == uri)
    {
        return;
    }
    let identity = http::identity(&asking.client, &uri).await;
    let mut found = found.lock().unwrap();
    // The service may have gone, or moved, meanwhile.
    if !found.services.get(&fullname).is_some_and(|s| s.uri == uri) {
        return;
    }
    let mut printer = match identity {
        Ok(Some(printer)) => printer,
        Ok(None) => {
            info!("IPP printer {uri}: no printer-device-id, it cannot be shown in the guest");
            found.services.remove(&fullname);
            return;
        }
        Err(e) => {
            info!("IPP printer {uri} did not answer: {e:#}");
            found.services.remove(&fullname);
            return;
        }
    };
    if printer.uuid.is_empty()
        && let Some(uuid) = uuid
    {
        printer.uuid = uuid;
    }
    // The name it announces itself by, as the system's printer search shows it: its
    // `printer-name` is often a host name.
    if !instance.is_empty() {
        printer.name = instance;
    }
    let key = printer.key().to_owned();
    if let Some(service) = found.services.get_mut(&fullname) {
        service.key = Some(key.clone());
    }
    let known = found.printers.entry(key).or_insert_with(|| Known {
        printer: printer.clone(),
        services: BTreeSet::new(),
    });
    // The encrypted way in, when there is one.
    if secure(&printer.uri) || !secure(&known.printer.uri) {
        info!("IPP printer {:?} at {}", printer.name, printer.uri);
        known.printer = printer;
    }
    known.services.insert(fullname);
    drop(found);
    changed();
}

impl Found {
    /// Whether no more services are kept track of.
    fn full(&self) -> bool {
        self.services.len() + self.scanners.len() >= MAX_SERVICES
    }

    /// The service `fullname` is gone: whether a printer or a scanner went with it.
    fn forget(&mut self, fullname: &str) -> bool {
        if let Some(scanner) = self.scanners.remove(fullname) {
            info!("eSCL scanner at {} is gone", scanner.url);
            return true;
        }
        let Some(Service {
            uri,
            key: Some(key),
        }) = self.services.remove(fullname)
        else {
            return false;
        };
        let Some(known) = self.printers.get_mut(&key) else {
            return false;
        };
        known.services.remove(fullname);
        if known.services.is_empty() {
            info!("IPP printer {:?} is gone", known.printer.name);
            self.printers.remove(&key);
            return true;
        }
        // The way in that went (its encrypted one, say): another of its services, the
        // encrypted one first.
        if known.printer.uri == uri {
            let mut left: Vec<&str> = known
                .services
                .iter()
                .filter_map(|s| self.services.get(s).map(|s| s.uri.as_str()))
                .collect();
            left.sort_by_key(|uri| !secure(uri));
            if let Some(&other) = left.first() {
                info!("IPP printer {:?} now at {other}", known.printer.name);
                known.printer.uri = other.to_owned();
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scanner(url: &str, uuid: Option<&str>, host: [u8; 4]) -> Scanner {
        Scanner {
            url: url.into(),
            uuid: uuid.map(normalized_uuid),
            host: Ipv4Addr::from(host),
        }
    }

    fn printer(uri: &str, uuid: &str) -> Printer {
        Printer {
            uri: uri.into(),
            uuid: uuid.into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_scanner_is_the_printer_s_by_uuid_then_by_host() {
        let scanners = [
            scanner("http://10.0.0.5:80/eSCL", Some("AAAA-1"), [10, 0, 0, 5]),
            scanner("https://10.0.0.5:443/eSCL", Some("aaaa-1"), [10, 0, 0, 5]),
            scanner("http://10.0.0.9:80/eSCL", Some("bbbb-2"), [10, 0, 0, 9]),
            scanner("http://10.0.0.7:8080/scan", None, [10, 0, 0, 7]),
        ];
        // By UUID, whatever the case, encrypted as the printer is.
        assert_eq!(
            scanner_of(
                scanners.iter(),
                &printer("ipp://10.0.0.5:631/ipp/print", "urn:uuid:aaaa-1")
            )
            .as_deref(),
            Some("http://10.0.0.5:80/eSCL")
        );
        assert_eq!(
            scanner_of(
                scanners.iter(),
                &printer("ipps://10.0.0.5:443/ipp/print", "urn:uuid:aaaa-1")
            )
            .as_deref(),
            Some("https://10.0.0.5:443/eSCL")
        );
        // By UUID, though on another host.
        assert_eq!(
            scanner_of(
                scanners.iter(),
                &printer("ipp://10.0.0.6:631/ipp/print", "urn:uuid:BBBB-2")
            )
            .as_deref(),
            Some("http://10.0.0.9:80/eSCL")
        );
        // Without a UUID that matches: by host.
        assert_eq!(
            scanner_of(
                scanners.iter(),
                &printer("ipps://10.0.0.7:443/ipp/print", "urn:uuid:cccc-3")
            )
            .as_deref(),
            Some("http://10.0.0.7:8080/scan")
        );
        assert_eq!(
            scanner_of(
                scanners.iter(),
                &printer("ipp://10.0.0.7:631/ipp/print", "")
            )
            .as_deref(),
            Some("http://10.0.0.7:8080/scan")
        );
        // Neither.
        assert_eq!(
            scanner_of(
                scanners.iter(),
                &printer("ipp://10.0.0.8:631/ipp/print", "urn:uuid:dddd-4")
            ),
            None
        );
    }

    #[test]
    fn uuids_read_as_printers_give_them() {
        assert_eq!(normalized_uuid("E3248000-80CE"), "urn:uuid:e3248000-80ce");
        assert_eq!(normalized_uuid("urn:uuid:AB"), "urn:uuid:ab");
    }
}
