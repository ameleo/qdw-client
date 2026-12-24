// SPDX-License-Identifier: GPL-3.0-only

//! A desktop through the connection broker (qdw-broker): the user signs in in the system's
//! browser (OAuth 2.0 for native apps, RFC 8252: a loopback redirect and PKCE S256), the
//! broker gives an access token and a refresh token, and for each connection a single-use
//! ticket that opens the desktop's signalling WebSocket.
//!
//! The broker's endpoints:
//! - `GET /auth/client?redirect_uri&state&code_challenge&code_challenge_method=S256`, in the
//!   browser, which comes back to `http://127.0.0.1:<port>/cb?code&state`;
//! - `POST /api/client/token`, form-encoded: `grant_type=authorization_code` with `code`,
//!   `code_verifier` and `redirect_uri`, or `grant_type=refresh_token` with `refresh_token`;
//!   the refresh token changes at each use, and an old one replayed revokes them all;
//! - `POST /api/portal/desktop/<vm>/ticket` with the access token: `{"ticket": "…"}`, valid
//!   once and for 30 seconds, for `/portal/desktop/<vm>/signal?ticket=…`.

use crate::t;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use log::info;
use sha2::Digest as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::signalling::{HttpRefused, Unreachable};
use crate::tls::Fingerprint;

/// How long the user has to sign in in the browser.
const SIGN_IN_TIME: Duration = Duration::from_secs(300);
/// How long a request to the broker may take.
const REQUEST_TIME: Duration = Duration::from_secs(15);
/// How long a connection to the sign-in's callback has to send its request: one that sends
/// nothing would keep the browser's from being read.
const CALLBACK_READ_TIME: Duration = Duration::from_secs(5);
/// An access token is renewed this long before it expires: a ticket asked with it must not
/// meet its end on the way.
const EXPIRY_MARGIN: Duration = Duration::from_secs(30);

/// A desktop the broker serves: its signalling URL, as the client is given it
/// (`wss://broker/portal/desktop/<vm>/signal`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Desktop {
    /// The broker's origin, `https://host[:port]`.
    pub origin: String,
    /// The VM's UUID.
    pub vm: String,
    /// The signalling URL, without its ticket.
    pub signal: String,
}

impl Desktop {
    /// The desktop the signalling URL `url` opens through a broker, if it is one
    /// (`/portal/desktop/<vm>/signal`).
    pub fn of(url: &str) -> Option<Desktop> {
        let (scheme, rest) = url.split_once("://")?;
        let scheme = match scheme {
            "wss" => "https",
            // The broker's tokens go in the clear: only to this machine.
            "ws" if crate::signalling::protects_account(url) => "http",
            _ => return None,
        };
        let (authority, path) = rest.split_once('/')?;
        let vm = path
            .strip_prefix("portal/desktop/")?
            .strip_suffix("/signal")?;
        if vm.is_empty() || vm.contains('/') {
            return None;
        }
        Some(Desktop {
            origin: format!("{scheme}://{authority}"),
            vm: vm.to_string(),
            signal: url.to_string(),
        })
    }

    /// The signalling URL with `ticket`.
    pub fn with_ticket(&self, ticket: &str) -> String {
        format!("{}?ticket={}", self.signal, urlencoding(ticket))
    }
}

/// `value` percent-encoded for a query (RFC 3986's unreserved characters as they are).
fn urlencoding(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The broker's tokens for this client.
#[derive(Debug, Clone)]
pub struct Tokens {
    pub access: String,
    /// Changes at each refresh: the new one must be kept in place of the old.
    pub refresh: String,
    /// When the access token is to be renewed.
    pub renew_at: Instant,
}

impl Tokens {
    pub fn fresh(&self) -> bool {
        Instant::now() < self.renew_at
    }
}

/// The broker no longer takes the refresh token (expired, revoked, the account gone): the user
/// signs in again.
#[derive(Debug, Clone, Copy)]
pub struct SignInAgain;

impl std::fmt::Display for SignInAgain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the broker asks to sign in again")
    }
}

impl std::error::Error for SignInAgain {}

/// The broker's access token is refused: refresh it, or sign in again.
#[derive(Debug, Clone, Copy)]
pub struct Unauthorized;

impl std::fmt::Display for Unauthorized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the broker refused the access token")
    }
}

impl std::error::Error for Unauthorized {}

/// A PKCE verifier and its S256 challenge (RFC 7636).
struct Pkce {
    verifier: String,
    challenge: String,
}

fn random_text(bytes: usize) -> Result<String> {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).map_err(|e| anyhow!("no random numbers: {e}"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buffer))
}

impl Pkce {
    fn new() -> Result<Pkce> {
        // 32 bytes: 43 characters, the least RFC 7636 allows.
        let verifier = random_text(32)?;
        Ok(Pkce {
            challenge: challenge_of(&verifier),
            verifier,
        })
    }
}

fn challenge_of(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier))
}

/// The broker of a desktop, over HTTPS with the same trust as the signalling: the system's,
/// or a certificate the user accepted.
pub struct Broker {
    origin: String,
    http: reqwest::Client,
    refused: crate::tls::RefusedSlot,
}

#[derive(serde::Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
    refresh_token: String,
}

#[derive(serde::Deserialize)]
struct TicketResponse {
    ticket: String,
}

#[derive(serde::Deserialize)]
struct ErrorResponse {
    error: String,
}

impl Broker {
    pub fn new(origin: &str, pinned: &[Fingerprint]) -> Result<Broker> {
        let (tls, refused) = crate::tls::client_config(pinned)?;
        let http = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .timeout(REQUEST_TIME)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("no HTTPS client")?;
        Ok(Broker {
            origin: origin.trim_end_matches('/').to_string(),
            http,
            refused,
        })
    }

    /// A failed request: the certificate the user is to decide on, or the broker unreachable.
    fn failed(&self, e: reqwest::Error) -> anyhow::Error {
        if let Some(untrusted) = self.refused.lock().unwrap().take() {
            return untrusted.into();
        }
        anyhow::Error::new(e)
            .context(format!("no answer from the broker {}", self.origin))
            .context(Unreachable)
    }

    /// Signs the user in through the system's browser: `open` opens the URL it is given.
    /// Waits for the browser to come back, for [`SIGN_IN_TIME`] at most.
    pub async fn sign_in(&self, open: impl FnOnce(&str) -> Result<()>) -> Result<Tokens> {
        // The loopback of RFC 8252 7.3: any port, the broker takes the one it is told.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("no loopback port for the sign-in")?;
        let port = listener.local_addr()?.port();
        let redirect = format!("http://127.0.0.1:{port}/cb");
        let state = random_text(16)?;
        let pkce = Pkce::new()?;
        let url = format!(
            "{}/auth/client?redirect_uri={}&state={}&code_challenge={}&code_challenge_method=S256",
            self.origin,
            urlencoding(&redirect),
            urlencoding(&state),
            pkce.challenge
        );
        info!("signing in to the broker {} in the browser", self.origin);
        open(&url)?;
        let code = tokio::time::timeout(SIGN_IN_TIME, callback(&listener, &state))
            .await
            .map_err(|_| anyhow!("not signed in within {SIGN_IN_TIME:?}"))??;
        self.token(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("code_verifier", &pkce.verifier),
            ("redirect_uri", &redirect),
        ])
        .await
    }

    /// New tokens for the `refresh` token, which the broker then no longer takes.
    pub async fn refresh(&self, refresh: &str) -> Result<Tokens> {
        self.token(&[("grant_type", "refresh_token"), ("refresh_token", refresh)])
            .await
    }

    async fn token(&self, form: &[(&str, &str)]) -> Result<Tokens> {
        let response = self
            .http
            .post(format!("{}/api/client/token", self.origin))
            .form(form)
            .send()
            .await
            .map_err(|e| self.failed(e))?;
        let status = response.status();
        if status.is_success() {
            let tokens: TokenResponse = response
                .json()
                .await
                .context("unreadable tokens from the broker")?;
            let lifetime = Duration::from_secs(tokens.expires_in);
            return Ok(Tokens {
                access: tokens.access_token,
                refresh: tokens.refresh_token,
                renew_at: Instant::now() + lifetime.saturating_sub(EXPIRY_MARGIN),
            });
        }
        let body = response.text().await.unwrap_or_default();
        let error = serde_json::from_str::<ErrorResponse>(&body)
            .map(|e| e.error)
            .unwrap_or_default();
        if error == "invalid_grant" {
            return Err(SignInAgain.into());
        }
        Err(anyhow!("the broker refused the tokens ({status}): {body}").context(Unreachable))
    }

    /// A single-use ticket to the signalling of the desktop `vm`, with the `access` token.
    pub async fn ticket(&self, access: &str, vm: &str) -> Result<String> {
        let response = self
            .http
            .post(format!(
                "{}/api/portal/desktop/{}/ticket",
                self.origin,
                urlencoding(vm)
            ))
            .bearer_auth(access)
            .send()
            .await
            .map_err(|e| self.failed(e))?;
        let status = response.status();
        if status.is_success() {
            let ticket: TicketResponse = response
                .json()
                .await
                .context("unreadable ticket from the broker")?;
            return Ok(ticket.ticket);
        }
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(Unauthorized.into());
        }
        let reason = response.text().await.unwrap_or_default().trim().to_string();
        Err(HttpRefused {
            status: status.as_u16(),
            reason,
        }
        .into())
    }
}

/// Waits for the browser on `listener` to come back with the code for `state`, each connection
/// read apart: a browser's preconnection that sends nothing holds no other. Requests for
/// anything else (a favicon) get a 404, those with another state a 400 (any program of this
/// machine may connect: it cannot end the sign-in); the broker's refusal fails.
async fn callback(listener: &tokio::net::TcpListener, state: &str) -> Result<String> {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                if connections.len() < MAX_CALLBACK_CONNECTIONS {
                    connections.spawn(callback_request(stream, state.to_owned()));
                }
            }
            Some(done) = connections.join_next() => {
                if let Ok(Some(answer)) = done {
                    return answer;
                }
            }
        }
    }
}

/// Connections to the sign-in's callback read at once; any more are closed.
const MAX_CALLBACK_CONNECTIONS: usize = 16;

/// One connection to the sign-in's callback: the answer it brings, if it is the browser's.
async fn callback_request(
    mut stream: tokio::net::TcpStream,
    state: String,
) -> Option<Result<String>> {
    let mut request = Vec::new();
    let mut buffer = [0u8; 2048];
    // The request line and headers: a browser sends no body with its GET.
    tokio::time::timeout(CALLBACK_READ_TIME, async {
        while !request.windows(4).any(|w| w == b"\r\n\r\n") && request.len() < 16 * 1024 {
            let n = match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            request.extend_from_slice(&buffer[..n]);
        }
    })
    .await
    .ok()?;
    let head = String::from_utf8_lossy(&request);
    let target = head
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("GET "))
        .and_then(|rest| rest.split(' ').next())
        .unwrap_or("");
    let Some(query) = target.strip_prefix("/cb?") else {
        refuse(&mut stream, "404 Not Found").await;
        return None;
    };
    let Some(answer) = answer_of(query, &state) else {
        refuse(&mut stream, "400 Bad Request").await;
        return None;
    };
    let page = match &answer {
        Ok(_) => t!("sign_in.done"),
        Err(_) => t!("sign_in.failed"),
    };
    let language = crate::locale::current();
    let body = format!(
        "<!DOCTYPE html><html lang=\"{language}\"><head><meta charset=\"utf-8\"><title>qdwc</title></head>\
         <body style=\"font-family:'Segoe UI',sans-serif;margin:3em\"><p>{page}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
    Some(answer)
}

/// Answers a request to the callback with `status` alone.
async fn refuse(stream: &mut tokio::net::TcpStream, status: &str) {
    let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(response.as_bytes()).await;
}

/// The code in the callback's `query`, or the broker's refusal; `None` when it has another
/// state, not this sign-in's.
fn answer_of(query: &str, state: &str) -> Option<Result<String>> {
    let mut code = None;
    let mut returned = None;
    let mut error = None;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decoded(value);
        match key {
            "code" => code = Some(value),
            "state" => returned = Some(value),
            "error" => error = Some(value),
            _ => {}
        }
    }
    if returned.as_deref() != Some(state) {
        info!("sign-in: a callback with another state, ignored");
        return None;
    }
    if let Some(error) = error {
        return Some(Err(match error.as_str() {
            "access_denied" => anyhow!("the broker refused the sign-in"),
            _ => anyhow!("the sign-in failed: {error}"),
        }));
    }
    Some(
        code.filter(|c| !c.is_empty())
            .ok_or_else(|| anyhow!("the sign-in came back without a code")),
    )
}

pub(crate) fn percent_decoded(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
                continue;
            }
            (b'+', _) => out.push(b' '),
            (b, _) => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broker_desktop_is_told_from_its_url() {
        let desktop =
            Desktop::of("wss://broker.example/portal/desktop/b8ff54ee-77f5/signal").unwrap();
        assert_eq!(desktop.origin, "https://broker.example");
        assert_eq!(desktop.vm, "b8ff54ee-77f5");
        assert_eq!(
            desktop.with_ticket("A B"),
            "wss://broker.example/portal/desktop/b8ff54ee-77f5/signal?ticket=A%20B"
        );
        assert!(Desktop::of("wss://host:8090/vm/b8ff54ee/signal").is_none());
        assert!(Desktop::of("wss://broker.example/portal/desktop//signal").is_none());
    }

    #[test]
    fn the_challenge_is_rfc_7636_s() {
        // RFC 7636 appendix B.
        assert_eq!(
            challenge_of("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let pkce = Pkce::new().unwrap();
        assert_eq!(pkce.verifier.len(), 43);
        assert_eq!(pkce.challenge.len(), 43);
    }

    #[test]
    fn the_callback_s_state_is_checked() {
        assert_eq!(
            answer_of("state=s1&code=abc", "s1").unwrap().unwrap(),
            "abc"
        );
        assert!(answer_of("state=other&code=abc", "s1").is_none());
        assert!(answer_of("code=abc", "s1").is_none());
        assert!(
            answer_of("state=s1&error=access_denied", "s1")
                .unwrap()
                .is_err()
        );
        assert!(answer_of("state=s1", "s1").unwrap().is_err());
        assert_eq!(
            answer_of("code=a%2Bb%20c&state=s%3D1", "s=1")
                .unwrap()
                .unwrap(),
            "a+b c"
        );
    }

    #[tokio::test]
    async fn the_callback_outlasts_idle_and_stray_connections() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let waiting = tokio::spawn(async move { callback(&listener, "s1").await });
        // A connection that sends nothing, then one with another state.
        let _idle = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut stray = tokio::net::TcpStream::connect(address).await.unwrap();
        stray
            .write_all(b"GET /cb?state=other&code=x HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut browser = tokio::net::TcpStream::connect(address).await.unwrap();
        browser
            .write_all(b"GET /cb?state=s1&code=abc HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        stray.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
        assert_eq!(waiting.await.unwrap().unwrap(), "abc");
    }
}
