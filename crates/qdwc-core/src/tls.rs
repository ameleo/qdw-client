// SPDX-License-Identifier: GPL-3.0-only

//! Trust in the server's TLS certificate, as mstsc handles it: the system's verification first
//! (its certificate store, so a company's own authority is trusted), and when that fails the user
//! may accept the certificate. An accepted certificate is pinned by its SHA-256 fingerprint: the
//! next connections accept that certificate, and only it.

use std::fmt;
use std::sync::{Arc, Mutex};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};

/// SHA-256 of a certificate's DER encoding.
pub type Fingerprint = [u8; 32];

pub fn fingerprint(der: &[u8]) -> Fingerprint {
    Sha256::digest(der).into()
}

/// The fingerprint as Windows shows it: hexadecimal bytes separated by colons.
pub fn fingerprint_text(fingerprint: &Fingerprint) -> String {
    fingerprint
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// The server's certificate failed the system's verification and is not pinned. Returned by
/// [`crate::signalling::connect`] inside its error: the caller may ask the user and connect
/// again with the certificate pinned.
#[derive(Debug, Clone)]
pub struct UntrustedCertificate {
    /// The server's certificate, DER encoded.
    pub der: Vec<u8>,
    pub fingerprint: Fingerprint,
    /// Why the system refused it.
    pub reason: String,
}

impl fmt::Display for UntrustedCertificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the server's certificate is not trusted ({}), fingerprint {}",
            self.reason,
            fingerprint_text(&self.fingerprint)
        )
    }
}

impl std::error::Error for UntrustedCertificate {}

/// Where the verifier leaves the certificate the system refused.
pub type RefusedSlot = Arc<Mutex<Option<UntrustedCertificate>>>;

#[derive(Debug)]
struct Verifier {
    system: rustls_platform_verifier::Verifier,
    pinned: Vec<Fingerprint>,
    provider: Arc<CryptoProvider>,
    /// The certificate the system refused, for the caller to show.
    refused: RefusedSlot,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp = fingerprint(end_entity);
        // A pinned certificate is accepted as is: the user checked it once. The handshake
        // signatures are still verified below, so the server must hold its private key.
        if self.pinned.contains(&fp) {
            return Ok(ServerCertVerified::assertion());
        }
        self.system
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
            .inspect_err(|e| {
                *self.refused.lock().unwrap() = Some(UntrustedCertificate {
                    der: end_entity.to_vec(),
                    fingerprint: fp,
                    reason: e.to_string(),
                });
            })
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// A TLS configuration that trusts what the system trusts, plus the `pinned` certificates. A
/// certificate refused during the handshake is left in the returned slot.
pub fn client_config(pinned: &[Fingerprint]) -> Result<(ClientConfig, RefusedSlot), rustls::Error> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let refused = Arc::new(Mutex::new(None));
    let verifier = Verifier {
        system: rustls_platform_verifier::Verifier::new(provider.clone())?,
        pinned: pinned.to_vec(),
        provider: provider.clone(),
        refused: refused.clone(),
    };
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok((config, refused))
}

/// Accepts any certificate, its handshake signatures still checked: a printer's, which is
/// self-signed nearly always, and named by its address on the local network.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// The TLS configuration for `ipps://` printers: encrypted, any certificate accepted, as a
/// computer printing to them on its own network does.
pub fn printer_config() -> Result<ClientConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    Ok(ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        .with_no_client_auth())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Recorded signalling must not be readable by a later quantum computer.
    #[test]
    fn the_post_quantum_key_exchange_comes_first() {
        let (config, _) = client_config(&[]).unwrap();
        assert_eq!(
            config.crypto_provider().kx_groups[0].name(),
            rustls::NamedGroup::X25519MLKEM768
        );
    }

    #[test]
    fn fingerprint_as_windows_shows_it() {
        let fp = fingerprint(b"");
        assert_eq!(
            fingerprint_text(&fp),
            "E3:B0:C4:42:98:FC:1C:14:9A:FB:F4:C8:99:6F:B9:24:27:AE:41:E4:64:9B:93:4C:A4:95:99:1B:78:52:B8:55"
        );
    }
}
