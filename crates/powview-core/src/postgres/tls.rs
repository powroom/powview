//! TLS for connections to PostgreSQL.

use std::sync::{Arc, LazyLock};

use postgres_protocol::authentication::sasl::ChannelBinding;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme};
use rustls_platform_verifier::BuilderVerifierExt;
use sha2::{Digest, Sha256, Sha384, Sha512};
use tokio_rustls::TlsConnector;
use x509_cert::Certificate;
use x509_cert::der::oid::db::rfc5912;
use x509_cert::der::{Decode, EncodeValue};

static PROVIDER: LazyLock<Arc<CryptoProvider>> =
    LazyLock::new(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));

/// Why TLS could not be set up. The two kinds have different causes and messages.
#[derive(Debug)]
pub(super) enum SetupError {
    /// The cryptography provider offers no TLS protocol versions.
    Protocols(rustls::Error),
    /// The operating system's certificates could not be loaded.
    Certificates(rustls::Error),
}

/// TLS that only encrypts (`sslmode=require`): every certificate is accepted.
pub(super) fn encrypting() -> Result<TlsConnector, SetupError> {
    let config = ClientConfig::builder_with_provider(PROVIDER.clone())
        .with_safe_default_protocol_versions()
        .map_err(SetupError::Protocols)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate))
        .with_no_client_auth();
    Ok(Arc::new(config).into())
}

/// TLS that also proves the server's identity (`sslmode=verify-full`): the certificate must name
/// the host and come from an authority that the operating system trusts.
pub(super) fn verifying() -> Result<TlsConnector, SetupError> {
    let config = ClientConfig::builder_with_provider(PROVIDER.clone())
        .with_safe_default_protocol_versions()
        .map_err(SetupError::Protocols)?
        .with_platform_verifier()
        .map_err(SetupError::Certificates)?
        .with_no_client_auth();
    Ok(Arc::new(config).into())
}

/// Accepts every certificate, but checks that the server holds its private key. SCRAM channel
/// binding relies on that.
#[derive(Debug)]
struct AnyCertificate;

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
        verify_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        PROVIDER
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Checks that the handshake was signed with the key of the certificate.
///
/// Only the key is read, because rustls refuses X.509 version 1 certificates. The `openssl`
/// commands in PostgreSQL's documentation make such certificates with OpenSSL before 3.2.
fn verify_signature(
    message: &[u8],
    certificate: &CertificateDer<'_>,
    signed: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, rustls::Error> {
    let certificate =
        Certificate::from_der(certificate).map_err(|_| CertificateError::BadEncoding)?;
    let key = certificate.tbs_certificate().subject_public_key_info();
    let mut key_algorithm = Vec::new();
    key.algorithm
        .encode_value(&mut key_algorithm)
        .map_err(|_| CertificateError::BadEncoding)?;
    let valid = PROVIDER
        .signature_verification_algorithms
        .mapping
        .iter()
        .filter(|(scheme, _)| *scheme == signed.scheme)
        .flat_map(|(_, algorithms)| *algorithms)
        .filter(|algorithm| *algorithm.public_key_alg_id() == *key_algorithm)
        .any(|algorithm| {
            algorithm
                .verify_signature(
                    key.subject_public_key.raw_bytes(),
                    message,
                    signed.signature(),
                )
                .is_ok()
        });
    if valid {
        Ok(HandshakeSignatureValid::assertion())
    } else {
        Err(CertificateError::BadSignature.into())
    }
}

/// What ties a SCRAM sign-in to this TLS connection: the hash of the server's certificate
/// (`tls-server-end-point`, RFC 5929). `None` when the certificate's signature algorithm has no
/// hash of its own, such as Ed25519.
pub(super) fn channel_binding(certificate: &CertificateDer<'_>) -> Option<ChannelBinding> {
    let parsed = Certificate::from_der(certificate).ok()?;
    let hash = match parsed.signature_algorithm().oid {
        rfc5912::SHA_1_WITH_RSA_ENCRYPTION
        | rfc5912::SHA_256_WITH_RSA_ENCRYPTION
        | rfc5912::ECDSA_WITH_SHA_256 => Sha256::digest(certificate).to_vec(),
        rfc5912::SHA_384_WITH_RSA_ENCRYPTION | rfc5912::ECDSA_WITH_SHA_384 => {
            Sha384::digest(certificate).to_vec()
        }
        rfc5912::SHA_512_WITH_RSA_ENCRYPTION | rfc5912::ECDSA_WITH_SHA_512 => {
            Sha512::digest(certificate).to_vec()
        }
        _ => return None,
    };
    Some(ChannelBinding::tls_server_end_point(hash))
}
