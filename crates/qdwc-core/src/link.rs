// SPDX-License-Identifier: GPL-3.0-only

//! The client's links, `qdwc://connect?broker=<origin>&vm=<uuid>`: the broker's web portal
//! opens a desktop in the installed client with one, as AVD's `ms-avd:` or Horizon's
//! `vmware-view://`. Or `qdwc://connect?server=<origin>&vm=<uuid>`: the server's own page
//! opens one of its VMs, signalled directly (`/vm/<uuid>/signal`, the user and password in
//! the Hello), with no broker.
//!
//! Any web page can open such a link, so it says which desktop and nothing more: no token,
//! no ticket, no option. The client signs in itself, and decides itself what it redirects.
//! The broker or server is an HTTPS origin (HTTP on this machine only, for tests), and the
//! user confirms one the first time (the caller's part).

use anyhow::{Result, anyhow, bail};

use crate::broker::percent_decoded;

/// The scheme of the client's links.
pub const SCHEME: &str = "qdwc";

/// A desktop a link opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// What `origin` is.
    pub through: Through,
    /// The broker's or server's origin, `https://host[:port]`, its host in lower case.
    pub origin: String,
    /// The desktop's VM, a UUID in lower case.
    pub vm: String,
}

/// Whom a link connects through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Through {
    /// A connection broker: the user signs in to it (`broker=`).
    Broker,
    /// The server itself: the user gives its user and password (`server=`).
    Server,
}

/// Whether `arg` is one of the client's links, rather than an address or an option.
pub fn is_link(arg: &str) -> bool {
    arg.split_once(':')
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case(SCHEME))
}

impl Link {
    /// The desktop `url` opens, if it is a valid link.
    pub fn parse(url: &str) -> Result<Link> {
        let (scheme, rest) = url
            .split_once(':')
            .ok_or_else(|| anyhow!("not a {SCHEME} link"))?;
        if !scheme.eq_ignore_ascii_case(SCHEME) {
            bail!("not a {SCHEME} link");
        }
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        let (action, query) = rest.split_once('?').unwrap_or((rest, ""));
        // Browsers may add a slash after the action; a fragment is no part of it.
        let query = query.split('#').next().unwrap_or("");
        if !action.trim_end_matches('/').eq_ignore_ascii_case("connect") {
            bail!("unknown link action {action:?}");
        }
        let mut broker = None;
        let mut server = None;
        let mut vm = None;
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let slot = match key {
                "broker" => &mut broker,
                "server" => &mut server,
                "vm" => &mut vm,
                // Anything else is ignored: a link never sets an option.
                _ => continue,
            };
            if slot.replace(percent_decoded(value)).is_some() {
                bail!("the link gives {key} twice");
            }
        }
        let (through, origin) = match (broker, server) {
            (Some(broker), None) => (Through::Broker, origin(&broker)?),
            (None, Some(server)) => (Through::Server, origin(&server)?),
            (Some(_), Some(_)) => bail!("the link names both a broker and a server"),
            (None, None) => bail!("the link names no broker or server"),
        };
        let vm = vm.ok_or_else(|| anyhow!("the link names no desktop"))?;
        if !is_uuid(&vm) {
            bail!("the link's desktop is not a UUID: {vm:?}");
        }
        Ok(Link {
            through,
            origin,
            vm: vm.to_ascii_lowercase(),
        })
    }

    /// The desktop's signalling URL: on its broker, or on its server directly.
    pub fn signalling_url(&self) -> String {
        let (scheme, authority) = self.origin.split_once("://").unwrap_or(("https", ""));
        let scheme = if scheme == "http" { "ws" } else { "wss" };
        match self.through {
            Through::Broker => format!("{scheme}://{authority}/portal/desktop/{}/signal", self.vm),
            Through::Server => format!("{scheme}://{authority}/vm/{}/signal", self.vm),
        }
    }
}

/// `value` as a broker's or server's origin: `https://host[:port]`, or `http://` to this
/// machine; no user, path, query or fragment. Written one way only, as the user's word for it
/// is kept by origin: without its scheme's default port, nor the final dot of a host name.
fn origin(value: &str) -> Result<String> {
    let (scheme, rest) = value
        .split_once("://")
        .ok_or_else(|| anyhow!("the broker is not a URL: {value:?}"))?;
    let scheme = scheme.to_ascii_lowercase();
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty() || authority.contains(['/', '?', '#', '@', '\\']) {
        bail!("the broker must be an origin alone: {value:?}");
    }
    let (host, port) = match authority.strip_prefix('[') {
        Some(bracketed) => {
            let (host, after) = bracketed
                .split_once(']')
                .ok_or_else(|| anyhow!("unreadable broker address: {value:?}"))?;
            if host.is_empty() || !host.chars().all(|c| c.is_ascii_hexdigit() || c == ':') {
                bail!("unreadable broker address: {value:?}");
            }
            (format!("[{}]", host.to_ascii_lowercase()), after)
        }
        None => {
            // The port with its colon, as after a bracketed address.
            let host = authority.split(':').next().unwrap_or(authority);
            let port = &authority[host.len()..];
            // `example.org.` is `example.org`.
            let host = host.strip_suffix('.').unwrap_or(host);
            let valid = |label: &str| {
                !label.is_empty()
                    && label.len() <= 63
                    && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                    && !label.starts_with('-')
                    && !label.ends_with('-')
            };
            if host.len() > 253 || !host.split('.').all(valid) {
                bail!("unreadable broker address: {value:?}");
            }
            (host.to_ascii_lowercase(), port)
        }
    };
    let port = match port {
        "" => String::new(),
        port => {
            let digits = port
                .strip_prefix(':')
                .ok_or_else(|| anyhow!("unreadable broker address: {value:?}"))?;
            let number: u16 = digits
                .parse()
                .map_err(|_| anyhow!("unreadable broker port: {value:?}"))?;
            if number == 0 || digits.starts_with('0') {
                bail!("unreadable broker port: {value:?}");
            }
            match (scheme.as_str(), number) {
                ("https", 443) | ("http", 80) => String::new(),
                _ => format!(":{number}"),
            }
        }
    };
    match scheme.as_str() {
        "https" => {}
        // Unencrypted only to this machine: a broker under test.
        "http" if matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]") => {}
        _ => bail!("the broker must be reached over HTTPS: {value:?}"),
    }
    Ok(format!("{scheme}://{host}{port}"))
}

/// Whether `value` is a UUID (8-4-4-4-12 hexadecimal digits).
fn is_uuid(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, n)| g.len() == n && g.chars().all(|c| c.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VM: &str = "b8ff54ee-77f5-43dd-aa19-de8eaed5eb75";

    #[test]
    fn a_link_opens_a_desktop_on_its_broker() {
        let link = Link::parse(&format!(
            "qdwc://connect?broker=https%3A%2F%2FBroker.Example&vm={VM}"
        ))
        .unwrap();
        assert_eq!(link.through, Through::Broker);
        assert_eq!(link.origin, "https://broker.example");
        assert_eq!(link.vm, VM);
        assert_eq!(
            link.signalling_url(),
            format!("wss://broker.example/portal/desktop/{VM}/signal")
        );
        // A slash after the action, a port, the broker's trailing slash, the scheme's case.
        let link = Link::parse(&format!(
            "QDWC://connect/?vm={}&broker=https://broker.example:8443/",
            VM.to_uppercase()
        ))
        .unwrap();
        assert_eq!(link.origin, "https://broker.example:8443");
        assert_eq!(link.vm, VM);
        // HTTP to this machine, for a broker under test.
        let link = Link::parse(&format!(
            "qdwc://connect?broker=http://localhost:18090&vm={VM}"
        ))
        .unwrap();
        assert_eq!(
            link.signalling_url(),
            format!("ws://localhost:18090/portal/desktop/{VM}/signal")
        );
    }

    #[test]
    fn a_link_opens_a_vm_on_its_server() {
        let link = Link::parse(&format!(
            "qdwc://connect?server=https%3A%2F%2FHost.Example%3A8090&vm={VM}"
        ))
        .unwrap();
        assert_eq!(link.through, Through::Server);
        assert_eq!(link.origin, "https://host.example:8090");
        // Signalled directly, never as through a broker.
        assert_eq!(
            link.signalling_url(),
            format!("wss://host.example:8090/vm/{VM}/signal")
        );
        let link = Link::parse(&format!(
            "qdwc://connect?server=http://127.0.0.1:8091&vm={VM}"
        ))
        .unwrap();
        assert_eq!(
            link.signalling_url(),
            format!("ws://127.0.0.1:8091/vm/{VM}/signal")
        );
    }

    #[test]
    fn a_link_sets_no_option() {
        let link = Link::parse(&format!(
            "qdwc://connect?broker=https://broker.example&vm={VM}&quality=high&ticket=x"
        ))
        .unwrap();
        assert_eq!(link.origin, "https://broker.example");
    }

    #[test]
    fn an_origin_is_written_one_way() {
        for (broker, origin) in [
            ("https://Broker.Example:443", "https://broker.example"),
            ("https://broker.example.", "https://broker.example"),
            ("https://broker.example.:443/", "https://broker.example"),
            ("https://[::1]:443", "https://[::1]"),
            ("http://localhost:80", "http://localhost"),
            ("https://broker.example:80", "https://broker.example:80"),
        ] {
            let link = Link::parse(&format!("qdwc://connect?broker={broker}&vm={VM}")).unwrap();
            assert_eq!(link.origin, origin, "{broker}");
        }
        for wrong in [
            "https://broker.example..",
            "https://.",
            "https://broker..example",
        ] {
            assert!(
                Link::parse(&format!("qdwc://connect?broker={wrong}&vm={VM}")).is_err(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn a_doubtful_link_is_refused() {
        let refused = [
            // Not HTTPS, other than to this machine.
            format!("qdwc://connect?broker=http://broker.example&vm={VM}"),
            format!("qdwc://connect?broker=ftp://broker.example&vm={VM}"),
            // More than an origin.
            format!("qdwc://connect?broker=https://user@broker.example&vm={VM}"),
            format!("qdwc://connect?broker=https://broker.example/path&vm={VM}"),
            format!("qdwc://connect?broker=https://broker.example%3Fx%3D1&vm={VM}"),
            format!("qdwc://connect?broker=https://bro%20ker.example&vm={VM}"),
            format!("qdwc://connect?broker=https://broker.example:0&vm={VM}"),
            format!("qdwc://connect?broker=https://broker.example:99999&vm={VM}"),
            // A desktop that is not a UUID, a path in it.
            "qdwc://connect?broker=https://broker.example&vm=../../api".to_string(),
            "qdwc://connect?broker=https://broker.example&vm=".to_string(),
            // Twice, or missing.
            format!("qdwc://connect?broker=https://a.example&broker=https://b.example&vm={VM}"),
            format!("qdwc://connect?vm={VM}"),
            // A broker and a server, a server twice, a server as doubtful as a broker.
            format!("qdwc://connect?broker=https://a.example&server=https://a.example&vm={VM}"),
            format!("qdwc://connect?server=https://a.example&server=https://b.example&vm={VM}"),
            format!("qdwc://connect?server=http://host.example&vm={VM}"),
            format!("qdwc://connect?server=https://host.example/vm/x&vm={VM}"),
            "qdwc://connect?broker=https://broker.example".to_string(),
            // Another action, another scheme.
            format!("qdwc://open?broker=https://broker.example&vm={VM}"),
            format!("https://connect?broker=https://broker.example&vm={VM}"),
        ];
        for url in refused {
            assert!(Link::parse(&url).is_err(), "{url}");
        }
    }

    #[test]
    fn links_are_told_from_addresses() {
        assert!(is_link("qdwc://connect?vm=x"));
        assert!(is_link("QDWC:connect"));
        assert!(!is_link("https://host/vm/x/"));
        assert!(!is_link("--drive"));
        assert!(!is_link("host:8090/vm/x/"));
    }
}
