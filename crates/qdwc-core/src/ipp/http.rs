// SPDX-License-Identifier: GPL-3.0-only

//! IPP over HTTP to the network's printers (RFC 8010, section 4): `ipp://` is HTTP, `ipps://`
//! HTTPS, each request a POST of `application/ipp`.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::header::CONTENT_TYPE;

use super::{Printer, codec};

/// How long a printer has to take the connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a printer has to tell who it is.
const IDENTITY_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a printer has to give one of its files.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Redirections followed, all on the printer's host.
const MAX_REDIRECTS: usize = 5;

/// The HTTP clients for printers and scanners: HTTP/1.1 only, as printers speak it, any
/// certificate taken (see [`crate::tls::printer_config`]), never through a proxy.
///
/// A GET or HEAD is redirected only on the same host (any other redirection is the response).
/// Any other request never is: HTTP turns a POST redirected by 301, 302 or 303 into a GET
/// without its body, and a streamed body cannot be sent again for a 307 or 308.
#[derive(Clone)]
pub struct Client {
    read: reqwest::Client,
    write: reqwest::Client,
}

impl Client {
    /// A GET of `url`.
    pub fn get(&self, url: impl reqwest::IntoUrl) -> reqwest::RequestBuilder {
        self.read.get(url)
    }

    /// A `method` request of `url`, redirected only if it is a GET or a HEAD.
    pub fn request(&self, method: reqwest::Method, url: reqwest::Url) -> reqwest::RequestBuilder {
        let client = if matches!(method, reqwest::Method::GET | reqwest::Method::HEAD) {
            &self.read
        } else {
            &self.write
        };
        client.request(method, url)
    }
}

pub fn client() -> Result<Client> {
    let builder = || -> Result<reqwest::ClientBuilder> {
        Ok(reqwest::Client::builder()
            .use_preconfigured_tls(crate::tls::printer_config()?)
            .http1_only()
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT))
    };
    let redirect = reqwest::redirect::Policy::custom(|attempt| {
        let host = attempt.url().host_str().map(str::to_owned);
        let same = attempt
            .previous()
            .first()
            .is_some_and(|first| first.host_str().map(str::to_owned) == host);
        if same && attempt.previous().len() <= MAX_REDIRECTS {
            attempt.follow()
        } else {
            attempt.stop()
        }
    });
    Ok(Client {
        read: builder()?.redirect(redirect).build()?,
        write: builder()?
            .redirect(reqwest::redirect::Policy::none())
            .build()?,
    })
}

/// `url` if it is a file of the printer at `uri`: `http` or `https`, on its host. Anything
/// else would make the client reach, for the server, what the printer does not serve.
pub fn file_url(uri: &str, url: &str) -> Result<reqwest::Url> {
    let printer = url_of(uri)
        .and_then(|u| reqwest::Url::parse(&u).ok())
        .with_context(|| format!("not an IPP URI: {uri}"))?;
    let url = reqwest::Url::parse(url).with_context(|| format!("not a URL: {url}"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "not an HTTP URL: {url}"
    );
    ensure!(
        url.host().is_some() && url.host() == printer.host(),
        "{url} is not on the printer's host"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "{url} carries credentials"
    );
    Ok(url)
}

/// A file of a printer: its HTTP status, Content-Type and body, at most `max` bytes.
pub async fn fetch(
    client: &Client,
    url: reqwest::Url,
    max: usize,
) -> Result<(u16, String, Vec<u8>)> {
    let response = client.get(url).timeout(FETCH_TIMEOUT).send().await?;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let body = body(response, max).await.context("the file")?;
    Ok((status, content_type, body))
}

/// IPP's port, for `ipp` and `ipps` alike (RFC 8010 section 4.1, RFC 7472 section 4).
const IPP_PORT: u16 = 631;

/// The HTTP URL of a printer's IPP URI: on port 631 when the URI has none, not on HTTP's.
pub fn url_of(uri: &str) -> Option<String> {
    let (scheme, rest) = if let Some(rest) = uri.strip_prefix("ipps://") {
        ("https", rest)
    } else {
        ("http", uri.strip_prefix("ipp://")?)
    };
    let (authority, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    // A port is digits after the last colon, past an IPv6 address's brackets.
    let has_port = authority
        .rsplit_once(':')
        .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
    if has_port {
        Some(format!("{scheme}://{rest}"))
    } else {
        let host = authority.strip_suffix(':').unwrap_or(authority);
        Some(format!("{scheme}://{host}:{IPP_PORT}{path}"))
    }
}

/// How much of a printer's or scanner's description is read: far more than any gives.
const MAX_DESCRIPTION: usize = 1024 * 1024;

/// The body of `response`, at most `max` bytes: read as it comes, so that a body without end
/// is cut short rather than taken whole.
pub async fn body(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    if let Some(length) = response.content_length() {
        ensure!(
            length <= max as u64,
            "the body is too large ({length} bytes)"
        );
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            body.len() + chunk.len() <= max,
            "the body is too large (over {max} bytes)"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// POSTs `body` to the printer `uri`, never redirected.
pub fn post(client: &Client, uri: &str, body: reqwest::Body) -> Result<reqwest::RequestBuilder> {
    let url = url_of(uri).with_context(|| format!("not an IPP URI: {uri}"))?;
    Ok(client
        .write
        .post(url)
        .header(CONTENT_TYPE, "application/ipp")
        .body(body))
}

/// The IPP URIs to try for what the user typed: an `ipp://` or `ipps://` URI as it is, else a
/// host (or host:port) at the usual places, the encrypted way first.
pub fn candidates(address: &str) -> Result<Vec<String>> {
    let address = address.trim();
    if address.starts_with("ipp://") || address.starts_with("ipps://") {
        let url = url_of(address).unwrap_or_default();
        let parsed = reqwest::Url::parse(&url).with_context(|| format!("not a URI: {address}"))?;
        ensure!(parsed.host().is_some(), "no host in {address}");
        return Ok(vec![address.to_owned()]);
    }
    ensure!(!address.is_empty(), "no address");
    // Parsed as the authority of an URL: a host name, an IPv4 address or [IPv6], and a port.
    let parsed = reqwest::Url::parse(&format!("http://{address}/"))
        .ok()
        .filter(|u| u.path() == "/" && u.query().is_none() && u.username().is_empty())
        .with_context(|| format!("not an address: {address}"))?;
    let host = parsed.host_str().context("no host")?.to_owned();
    Ok(match parsed.port() {
        Some(port) => vec![
            format!("ipps://{host}:{port}/ipp/print"),
            format!("ipp://{host}:{port}/ipp/print"),
            format!("ipp://{host}:{port}/ipp"),
        ],
        None => vec![
            format!("ipps://{host}:443/ipp/print"),
            format!("ipp://{host}:631/ipp/print"),
            format!("ipps://{host}:631/ipp/print"),
            format!("ipp://{host}:631/ipp"),
        ],
    })
}

/// The printer at the address the user typed (see [`candidates`]): the first of its URIs that
/// tells who it is, all asked at once.
pub async fn find(client: &Client, address: &str) -> Result<Printer> {
    let uris = candidates(address)?;
    let answers = futures::future::join_all(uris.iter().map(|uri| identity(client, uri))).await;
    let mut errors = Vec::new();
    for (uri, answer) in uris.iter().zip(answers) {
        match answer {
            Ok(Some(mut printer)) => {
                printer.scanner = scanner_on_host(client, &printer).await;
                return Ok(printer);
            }
            Ok(None) => errors.push(format!("{uri}: no printer-device-id")),
            Err(e) => errors.push(format!("{uri}: {e:#}")),
        }
    }
    anyhow::bail!("no IPP printer at {address} ({})", errors.join("; "))
}

/// The URL of an eSCL request: the scanner's `root` joined with `path` (what the guest asked
/// under `/eSCL`, from its `/`) and `query`. Only under the root, whatever the server asks: no
/// `.` or `..` segment, plain or encoded, no empty segment, nothing that leaves the root.
pub fn scan_url(root: &str, path: &str, query: &str) -> Result<reqwest::Url> {
    let base = reqwest::Url::parse(root).with_context(|| format!("not a URL: {root}"))?;
    ensure!(
        matches!(base.scheme(), "http" | "https"),
        "not an eSCL root: {root}"
    );
    // Empty for the root itself.
    ensure!(
        path.is_empty() || path.starts_with('/'),
        "not a path under the root: {path}"
    );
    ensure!(
        !path.contains(['?', '#', '\\']) && !query.contains('#'),
        "not a plain path: {path}"
    );
    let lower = path.to_ascii_lowercase();
    ensure!(
        !lower.contains("%2e") && !lower.contains("%2f") && !lower.contains("%5c"),
        "an encoded dot or slash: {path}"
    );
    ensure!(
        path.is_empty()
            || path[1..]
                .split('/')
                .all(|segment| !matches!(segment, "." | "..") && !segment.is_empty()),
        "not a plain path: {path}"
    );
    let mut url = reqwest::Url::parse(&format!("{}{path}", root.trim_end_matches('/')))
        .with_context(|| format!("not a path: {path}"))?;
    if !query.is_empty() {
        url.set_query(Some(query));
    }
    let root_path = base.path().trim_end_matches('/');
    let under = format!("{root_path}/");
    ensure!(
        url.scheme() == base.scheme()
            && url.host() == base.host()
            && url.port_or_known_default() == base.port_or_known_default()
            && (url.path().starts_with(&under) || path.is_empty() && url.path() == root_path),
        "{url} is not under {root}"
    );
    Ok(url)
}

/// How long a scanner has to say what it is.
const SCANNER_TIMEOUT: Duration = Duration::from_secs(10);

/// The scheme its scanner is best reached with: the printer's own, `https://` for an `ipps://`
/// printer, `http://` for an `ipp://` one. A device that took no TLS for its printer may have
/// one its scanner's HTTPS will not do either: the HP OfficeJet Pro 9010 only offers DHE key
/// exchanges, which rustls does not.
pub fn scanner_scheme(printer: &Printer) -> &'static str {
    if printer.uri.starts_with("ipps://") {
        "https://"
    } else {
        "http://"
    }
}

/// The eSCL root of the printer's scanner, asked on the printer's host (`/eSCL`, encrypted as
/// the printer is first), for a printer out of DNS-SD's reach: the scanner must give the
/// printer's UUID, when both have one.
pub async fn scanner_on_host(client: &Client, printer: &Printer) -> Option<String> {
    let host = url_of(&printer.uri)
        .and_then(|url| reqwest::Url::parse(&url).ok())
        .and_then(|url| url.host_str().map(str::to_owned))?;
    let mut roots = [
        format!("https://{host}:443/eSCL"),
        format!("http://{host}:80/eSCL"),
    ];
    if scanner_scheme(printer) == "http://" {
        roots.reverse();
    }
    let answers =
        futures::future::join_all(roots.iter().map(|root| scanner_uuid(client, root))).await;
    for (root, answer) in roots.into_iter().zip(answers) {
        match answer {
            Ok(uuid) if same_device(&printer.uuid, uuid.as_deref()) => {
                log::info!("IPP printer {:?}: eSCL scanner at {root}", printer.name);
                return Some(root);
            }
            Ok(uuid) => log::info!("{root}: another device's scanner ({uuid:?})"),
            Err(e) => log::debug!("{root}: no eSCL scanner: {e:#}"),
        }
    }
    None
}

/// The UUID an eSCL scanner gives in its capabilities, if any.
async fn scanner_uuid(client: &Client, root: &str) -> Result<Option<String>> {
    let response = client
        .get(format!("{root}/ScannerCapabilities"))
        .timeout(SCANNER_TIMEOUT)
        .send()
        .await?
        .error_for_status()?;
    let body = String::from_utf8_lossy(&body(response, MAX_DESCRIPTION).await?).into_owned();
    ensure!(
        xml_text(&body, "ScannerCapabilities").is_some(),
        "not eSCL capabilities"
    );
    Ok(xml_text(&body, "UUID").map(str::to_owned))
}

/// Whether a scanner of UUID `scanner` (if it gives one) is the printer of `printer_uuid` (a
/// `urn:uuid:` URI, or empty): the same UUID, or no UUID to tell them apart.
fn same_device(printer_uuid: &str, scanner: Option<&str>) -> bool {
    match scanner {
        Some(scanner) if !printer_uuid.is_empty() => {
            super::discovery::normalized_uuid(scanner) == printer_uuid.to_ascii_lowercase()
        }
        _ => true,
    }
}

/// The text of the first element named `local` (any namespace prefix) in `xml`; for an element
/// with children, what comes before the first.
fn xml_text<'a>(xml: &'a str, local: &str) -> Option<&'a str> {
    let mut rest = xml;
    while let Some(start) = rest.find('<') {
        rest = &rest[start + 1..];
        let end = rest.find('>')?;
        let tag = rest[..end].split_whitespace().next().unwrap_or("");
        let name = tag.rsplit(':').next().unwrap_or(tag);
        if !tag.starts_with(['/', '?', '!']) && name == local {
            let text = &rest[end + 1..];
            return Some(text[..text.find('<').unwrap_or(text.len())].trim());
        }
        rest = &rest[end + 1..];
    }
    None
}

/// The `ipps://` URI a printer at the `ipp://` `uri` sends to, answering `status` (and
/// `location`): 426 Upgrade Required, or a redirection to HTTPS on its own host. Its requests
/// are not followed there (see [`Client`]): the printer is asked again, as an `ipps://` one.
fn upgraded(uri: &str, status: u16, location: Option<&str>) -> Option<String> {
    let rest = uri.strip_prefix("ipp://")?;
    if status == 426 {
        return Some(format!("ipps://{rest}"));
    }
    if !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let from = reqwest::Url::parse(&url_of(uri)?).ok()?;
    let to = from.join(location?).ok()?;
    let same = to.scheme() == "https"
        && to.host() == from.host()
        && to.username().is_empty()
        && to.password().is_none();
    let port = to.port_or_known_default()?;
    same.then(|| {
        format!(
            "ipps://{}:{port}{}",
            to.host_str().unwrap_or_default(),
            to.path()
        )
    })
}

/// Who the printer at `uri` is; `None` when it has no `printer-device-id`, which the guest's
/// IPP class driver needs. A printer that wants TLS is asked again as an `ipps://` one, whose
/// URI it then has.
pub async fn identity(client: &Client, uri: &str) -> Result<Option<Printer>> {
    let mut uri = uri.to_owned();
    let mut asked_again = false;
    let response = loop {
        let request = codec::get_printer_attributes(&uri, 1, &codec::IDENTITY);
        let response = post(client, &uri, request.into())?
            .timeout(IDENTITY_TIMEOUT)
            .send()
            .await?;
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok());
        match upgraded(&uri, response.status().as_u16(), location) {
            Some(secure) if !asked_again => {
                log::info!("IPP printer {uri} wants TLS: asked again at {secure}");
                uri = secure;
                asked_again = true;
            }
            _ => break response.error_for_status()?,
        }
    };
    let uri = uri.as_str();
    let body = body(response, MAX_DESCRIPTION).await?;
    let attributes = codec::parse(&body).context("not an IPP response")?;
    ensure!(attributes.ok(), "IPP status {:#06x}", attributes.status);
    let Some(device_id) = attributes
        .text("printer-device-id")
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    let name = attributes
        .text("printer-name")
        .filter(|n| !n.is_empty())
        .or_else(|| attributes.text("printer-make-and-model"))
        .unwrap_or_else(|| uri.to_owned());
    Ok(Some(Printer {
        uri: uri.to_owned(),
        device_id,
        uuid: attributes.text("printer-uuid").unwrap_or_default(),
        name,
        scanner: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_printer_that_wants_tls_is_asked_again_with_ipps() {
        let uri = "ipp://10.0.0.5:631/ipp/print";
        assert_eq!(
            upgraded(uri, 426, None).as_deref(),
            Some("ipps://10.0.0.5:631/ipp/print")
        );
        assert_eq!(
            upgraded(uri, 301, Some("https://10.0.0.5/ipp/print")).as_deref(),
            Some("ipps://10.0.0.5:443/ipp/print")
        );
        assert_eq!(
            upgraded(uri, 307, Some("https://10.0.0.5:8443/ipp")).as_deref(),
            Some("ipps://10.0.0.5:8443/ipp")
        );
        for (status, location) in [
            (200, None),
            (301, None),
            (301, Some("http://10.0.0.5/ipp/print")),
            (301, Some("https://10.0.0.6/ipp/print")),
            (302, Some("https://user@10.0.0.5/ipp/print")),
        ] {
            assert_eq!(
                upgraded(uri, status, location),
                None,
                "{status} {location:?}"
            );
        }
        // Already encrypted: nothing more to ask.
        assert_eq!(upgraded("ipps://10.0.0.5/ipp/print", 426, None), None);
    }

    #[test]
    fn ipp_uris_give_http_urls() {
        assert_eq!(
            url_of("ipp://10.0.0.5:631/ipp/print").as_deref(),
            Some("http://10.0.0.5:631/ipp/print")
        );
        assert_eq!(
            url_of("ipps://10.0.0.5:443/ipp/print").as_deref(),
            Some("https://10.0.0.5:443/ipp/print")
        );
        assert_eq!(url_of("http://10.0.0.5/"), None);
    }

    #[test]
    fn an_ipp_uri_without_a_port_is_on_631() {
        for (uri, url) in [
            ("ipp://10.0.0.5/ipp/print", "http://10.0.0.5:631/ipp/print"),
            (
                "ipps://printer.local/ipp/print",
                "https://printer.local:631/ipp/print",
            ),
            ("ipp://10.0.0.5", "http://10.0.0.5:631"),
            ("ipp://10.0.0.5:/x", "http://10.0.0.5:631/x"),
            (
                "ipp://[fe80::1]/ipp/print",
                "http://[fe80::1]:631/ipp/print",
            ),
            ("ipp://[fe80::1]:8631/ipp", "http://[fe80::1]:8631/ipp"),
            (
                "ipp://10.0.0.5:80/ipp/print",
                "http://10.0.0.5:80/ipp/print",
            ),
        ] {
            assert_eq!(url_of(uri).as_deref(), Some(url), "{uri}");
        }
    }

    /// The body of a response that sends `chunks` chunks of `size` bytes, read up to `max`.
    async fn chunked_body(chunks: usize, size: usize, max: usize) -> Result<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = socket.read(&mut request).await;
            let mut answer = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            for _ in 0..chunks {
                answer.extend(format!("{size:x}\r\n").bytes());
                answer.extend(std::iter::repeat_n(b'x', size));
                answer.extend(b"\r\n");
            }
            answer.extend(b"0\r\n\r\n");
            let _ = socket.write_all(&answer).await;
        });
        let response = client()
            .unwrap()
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap();
        body(response, max).await
    }

    #[tokio::test]
    async fn a_body_is_read_up_to_its_bound() {
        assert_eq!(chunked_body(4, 1000, 4000).await.unwrap().len(), 4000);
        let error = chunked_body(5, 1000, 4000).await.unwrap_err();
        assert!(format!("{error:#}").contains("too large"), "{error:#}");
    }

    #[test]
    fn an_address_gives_the_usual_uris() {
        assert_eq!(
            candidates(" 192.0.2.249 ").unwrap(),
            vec![
                "ipps://192.0.2.249:443/ipp/print",
                "ipp://192.0.2.249:631/ipp/print",
                "ipps://192.0.2.249:631/ipp/print",
                "ipp://192.0.2.249:631/ipp",
            ]
        );
        assert_eq!(
            candidates("printer.example:8631").unwrap(),
            vec![
                "ipps://printer.example:8631/ipp/print",
                "ipp://printer.example:8631/ipp/print",
                "ipp://printer.example:8631/ipp",
            ]
        );
        assert_eq!(
            candidates("ipp://10.0.0.5:631/printers/hall").unwrap(),
            vec!["ipp://10.0.0.5:631/printers/hall"]
        );
        for wrong in ["", "10.0.0.5/ipp", "http://10.0.0.5/", "ipp://", "a b"] {
            assert!(candidates(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn scan_requests_stay_under_the_scanner_s_root() {
        let root = "https://10.0.0.5:443/eSCL";
        assert_eq!(
            scan_url(root, "/ScannerCapabilities", "").unwrap().as_str(),
            "https://10.0.0.5/eSCL/ScannerCapabilities"
        );
        assert_eq!(
            scan_url(root, "/ScanJobs/42/NextDocument", "")
                .unwrap()
                .as_str(),
            "https://10.0.0.5/eSCL/ScanJobs/42/NextDocument"
        );
        assert_eq!(
            scan_url("http://10.0.0.5:80/eSCL/", "/ScannerStatus", "a=1&b=2")
                .unwrap()
                .as_str(),
            "http://10.0.0.5/eSCL/ScannerStatus?a=1&b=2"
        );
        // The root itself.
        assert_eq!(
            scan_url("http://10.0.0.5:80/eSCL/", "", "")
                .unwrap()
                .as_str(),
            "http://10.0.0.5/eSCL"
        );
        for wrong in [
            "ScannerStatus",
            "/../index.html",
            "/./ScannerStatus",
            "/ScanJobs/../../hp/device",
            "/%2e%2e/index.html",
            "/%2E%2E%2Findex.html",
            "/a%2fb",
            "//evil.example/x",
            "/ScannerStatus?x=1",
            "/ScannerStatus#x",
            "/a\\..\\b",
            "/",
        ] {
            assert!(scan_url(root, wrong, "").is_err(), "{wrong}");
        }
        assert!(scan_url("ftp://10.0.0.5/eSCL", "/ScannerStatus", "").is_err());
    }

    #[test]
    fn a_scanner_on_the_host_is_the_printer_s_by_its_uuid() {
        let caps = r#"<?xml version="1.0" encoding="UTF-8"?>
<scan:ScannerCapabilities xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03">
  <pwg:Version>2.63</pwg:Version>
  <pwg:MakeAndModel>SHARP BP-50C45</pwg:MakeAndModel>
  <scan:UUID>485ADF00-1dd2-11b2-84cc-8c5219ab4d6d</scan:UUID>
</scan:ScannerCapabilities>"#;
        assert_eq!(xml_text(caps, "MakeAndModel"), Some("SHARP BP-50C45"));
        let uuid = xml_text(caps, "UUID");
        assert_eq!(uuid, Some("485ADF00-1dd2-11b2-84cc-8c5219ab4d6d"));
        assert!(xml_text(caps, "ScannerCapabilities").is_some());
        assert_eq!(xml_text(caps, "Missing"), None);
        let printer = "urn:uuid:485adf00-1dd2-11b2-84cc-8c5219ab4d6d";
        assert!(same_device(printer, uuid));
        assert!(!same_device(
            printer,
            Some("00000000-0000-0000-0000-000000000000")
        ));
        assert!(same_device(printer, None));
        assert!(same_device("", uuid));
    }

    #[test]
    fn only_the_printer_s_files_are_fetched() {
        let uri = "ipps://10.0.0.5:443/ipp/print";
        for ok in [
            "http://10.0.0.5/icons/large.png",
            "https://10.0.0.5:443/strings/en.strings",
            "http://10.0.0.5:8080/x",
        ] {
            assert!(file_url(uri, ok).is_ok(), "{ok}");
        }
        for refused in [
            "http://10.0.0.6/icon.png",
            "http://10.0.0.5.example.com/icon.png",
            "ftp://10.0.0.5/icon.png",
            "file:///C:/Windows/win.ini",
            "http://user:pass@10.0.0.5/icon.png",
            "not a url",
        ] {
            assert!(file_url(uri, refused).is_err(), "{refused}");
        }
    }
}
