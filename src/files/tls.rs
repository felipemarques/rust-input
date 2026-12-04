//! TLS of the file channel, with the same certificate as the input channel.
//!
//! Certificates are self signed, so the usual chain validation does not
//! apply: a connection is trusted by the fingerprint of the certificate
//! instead, like the input channel does. The accepting side requires a
//! certificate and then decides by what the client asks for: the file channel
//! only for authorized fingerprints, pairing (see [`crate::pairing`]) for
//! anyone holding the code. The connecting side of the file channel only
//! talks to the exact fingerprint of the device it already talks to over the
//! input channel; pairing learns the fingerprint and checks it with the code.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, RwLock},
};

use rustls::{
    ClientConfig, DigitallySignedStruct, DistinguishedName, Error, ServerConfig, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
};
use webrtc_dtls::crypto::Certificate;

use crate::crypto;

/// fingerprints authorized on this device, with their descriptions
pub(crate) type AuthorizedKeys = Arc<RwLock<HashMap<String, String>>>;

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn identity(cert: &Certificate) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
    let key = PrivatePkcs8KeyDer::from(cert.private_key.serialized_der.clone());
    (cert.certificate.clone(), PrivateKeyDer::Pkcs8(key))
}

/// configuration of the accepting side: any certificate gets through, the
/// fingerprint decides afterwards
pub(crate) fn server_config(cert: &Certificate) -> Result<Arc<ServerConfig>, Error> {
    let provider = provider();
    let verifier = AnyClient {
        provider: provider.clone(),
    };
    let (chain, key) = identity(cert);
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Arc::new(verifier))
        .with_single_cert(chain, key)?;
    Ok(Arc::new(config))
}

/// how many client configurations are kept, one per device talked to
const CLIENT_CONFIGS: usize = 16;

/// the certificate (its chain) and the fingerprint a configuration is for
type ClientKey = (Vec<Vec<u8>>, String);

static CLIENT_CACHE: Mutex<Vec<(ClientKey, Arc<ClientConfig>)>> = Mutex::new(Vec::new());

/// Configuration of the connecting side, talking to `fingerprint` only.
///
/// One is kept per certificate and fingerprint: building it parses the key
/// and starts a new store of sessions, which the next connection to the same
/// device resumes (no new signature of the client certificate) as long as
/// it is the same configuration. A new certificate drops the ones kept for
/// the old.
pub(crate) fn client_config(
    cert: &Certificate,
    fingerprint: String,
) -> Result<Arc<ClientConfig>, Error> {
    let chain: Vec<Vec<u8>> = cert.certificate.iter().map(|c| c.to_vec()).collect();
    let mut cache = CLIENT_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, config)) = cache
        .iter()
        .find(|((c, f), _)| *c == chain && *f == fingerprint)
    {
        return Ok(config.clone());
    }
    let config = build_client_config(cert, fingerprint.clone())?;
    // the certificate changed: nothing kept for the old one is of use
    cache.retain(|((c, _), _)| *c == chain);
    if cache.len() >= CLIENT_CONFIGS {
        cache.remove(0);
    }
    cache.push(((chain, fingerprint), config.clone()));
    Ok(config)
}

fn build_client_config(
    cert: &Certificate,
    fingerprint: String,
) -> Result<Arc<ClientConfig>, Error> {
    let provider = provider();
    let verifier = PinnedServer {
        fingerprint,
        provider: provider.clone(),
    };
    let (chain, key) = identity(cert);
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(chain, key)?;
    Ok(Arc::new(config))
}

/// configuration of the connecting side of pairing, which accepts any
/// certificate: pairing checks its fingerprint with the code
pub(crate) fn any_server_config(cert: &Certificate) -> Result<Arc<ClientConfig>, Error> {
    let provider = provider();
    let verifier = AnyServer {
        provider: provider.clone(),
    };
    let (chain, key) = identity(cert);
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(chain, key)?;
    Ok(Arc::new(config))
}

/// the name the connecting side asks for, certificates are not checked by name
pub(crate) fn server_name() -> ServerName<'static> {
    ServerName::try_from("rustinput").expect("valid name")
}

/// the fingerprint of the certificate the peer presented
pub(crate) fn peer_fingerprint(certs: Option<&[CertificateDer<'_>]>) -> Option<String> {
    certs
        .and_then(|c| c.first())
        .map(|c| crypto::generate_fingerprint(c))
}

fn signature_schemes(provider: &CryptoProvider) -> Vec<SignatureScheme> {
    provider
        .signature_verification_algorithms
        .supported_schemes()
}

#[derive(Debug)]
struct AnyClient {
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for AnyClient {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        // the signature in the handshake still proves the key behind it
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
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
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        signature_schemes(&self.provider)
    }
}

#[derive(Debug)]
struct AnyServer {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for AnyServer {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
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
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        signature_schemes(&self.provider)
    }
}

#[derive(Debug)]
struct PinnedServer {
    fingerprint: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedServer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if crypto::generate_fingerprint(end_entity) == self.fingerprint {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(Error::General(
                "the device answering is not the one of the input channel".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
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
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        signature_schemes(&self.provider)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    fn cert() -> Certificate {
        Certificate::generate_self_signed(["ignored".to_owned()]).expect("certificate")
    }

    async fn handshake(
        server: &Certificate,
        client: &Certificate,
        pinned: &Certificate,
    ) -> Result<String, String> {
        let acceptor = TlsAcceptor::from(server_config(server).expect("server config"));
        let connector = TlsConnector::from(
            client_config(client, crypto::certificate_fingerprint(pinned)).expect("client config"),
        );
        let (a, b) = tokio::io::duplex(64 * 1024);
        let accept = async move {
            let mut stream = acceptor.accept(a).await.map_err(|e| e.to_string())?;
            let fingerprint = peer_fingerprint(stream.get_ref().1.peer_certificates());
            stream.write_all(b"ok").await.map_err(|e| e.to_string())?;
            stream.flush().await.map_err(|e| e.to_string())?;
            fingerprint.ok_or_else(|| "no client certificate".to_owned())
        };
        let connect = async move {
            let mut stream = connector
                .connect(server_name(), b)
                .await
                .map_err(|e| e.to_string())?;
            let mut reply = [0; 2];
            stream
                .read_exact(&mut reply)
                .await
                .map_err(|e| e.to_string())?;
            Ok::<_, String>(())
        };
        let (accepted, connected) = tokio::join!(accept, connect);
        connected?;
        accepted
    }

    /// whether the file channel is authorized is decided after the
    /// handshake, by the fingerprint it reports
    #[tokio::test]
    async fn the_server_learns_the_client_fingerprint() {
        let (server, client) = (cert(), cert());
        let fingerprint = handshake(&server, &client, &server)
            .await
            .expect("handshake");
        assert_eq!(fingerprint, crypto::certificate_fingerprint(&client));
    }

    #[tokio::test]
    async fn a_different_server_is_refused() {
        let (server, client, expected) = (cert(), cert(), cert());
        assert!(handshake(&server, &client, &expected).await.is_err());
    }

    #[test]
    fn the_client_configuration_is_kept_per_certificate_and_fingerprint() {
        let (a, b, server) = (cert(), cert(), cert());
        let fingerprint = crypto::certificate_fingerprint(&server);
        let first = client_config(&a, fingerprint.clone()).expect("config");
        assert!(Arc::ptr_eq(
            &first,
            &client_config(&a, fingerprint.clone()).expect("config")
        ));
        // another device to talk to: another configuration
        let other = client_config(&a, crypto::certificate_fingerprint(&cert())).expect("config");
        assert!(!Arc::ptr_eq(&first, &other));
        // another certificate: new, and the old ones are dropped
        let renewed = client_config(&b, fingerprint.clone()).expect("config");
        assert!(!Arc::ptr_eq(&first, &renewed));
        assert!(!Arc::ptr_eq(
            &first,
            &client_config(&a, fingerprint).expect("config")
        ));
    }
}
