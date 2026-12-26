//! TLS for every driver: rustls with ring (the MongoDB driver only supports rustls, so this is
//! the one TLS stack in the app).
//!
//! - [`client_config`] turns an [`SslMode`] plus certificate files into a rustls config:
//!   `prefer` / `require` encrypt without verifying the certificate, `verify-ca` verifies the
//!   chain only, `verify-full` also the host name. Without a CA file the built-in Mozilla
//!   roots are used (like the MongoDB and MySQL drivers do).
//! - The name the certificate is checked against is always the database host the user typed,
//!   also when the bytes go through an SSH tunnel on 127.0.0.1.
//! - [`explain`] finds a rustls error anywhere in an error chain and says what is wrong in
//!   words: wrong CA, host name mismatch, expired, client certificate required…

use std::path::Path;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{ring as provider, CryptoProvider};
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
    ServerName, UnixTime,
};
use rustls::{
    AlertDescription, CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore,
};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::drivers::DbKind;
use crate::error::{DbError, DbResult, ErrorKind};
use crate::store::config::{SslMode, TlsFiles};

pub type TlsStream<S> = tokio_rustls::client::TlsStream<S>;

/// Codes of TLS errors (`DbError::code`), so tests and the UI can tell them apart.
pub mod code {
    pub const UNKNOWN_CA: &str = "TLS_UNKNOWN_CA";
    pub const HOSTNAME: &str = "TLS_HOSTNAME_MISMATCH";
    pub const EXPIRED: &str = "TLS_CERT_EXPIRED";
    pub const NOT_YET_VALID: &str = "TLS_CERT_NOT_YET_VALID";
    pub const INVALID_CERT: &str = "TLS_INVALID_CERT";
    pub const CLIENT_CERT_REQUIRED: &str = "TLS_CLIENT_CERT_REQUIRED";
    pub const CLIENT_CERT_REJECTED: &str = "TLS_CLIENT_CERT_REJECTED";
    pub const NOT_TLS: &str = "TLS_NOT_TLS";
    pub const NO_TLS_ON_SERVER: &str = "TLS_NOT_SUPPORTED_BY_SERVER";
    pub const HANDSHAKE: &str = "TLS_HANDSHAKE";
    pub const FILE: &str = "TLS_FILE";
    pub const KEY_PASSPHRASE: &str = "TLS_KEY_PASSPHRASE";
}

/// The `ring` provider. rustls 0.23.48 deprecates it for lacking post-quantum key exchange;
/// it is kept on purpose: `aws-lc-rs` would add a C/cmake build and megabytes to the app, and
/// database servers do not offer post-quantum groups yet.
#[allow(deprecated)]
pub fn crypto() -> Arc<CryptoProvider> {
    Arc::new(provider::default_provider())
}

/// What a TLS connection uses: mode, files and the client key's passphrase.
#[derive(Clone, Copy)]
pub struct TlsSettings<'a> {
    /// Only for the wording of hints (the option names differ per database).
    pub kind: DbKind,
    pub mode: SslMode,
    pub files: &'a TlsFiles,
    pub key_passphrase: Option<&'a str>,
}

impl TlsSettings<'_> {
    fn has_client_cert(&self) -> bool {
        self.files.cert_file.is_some()
    }

    /// How to keep encryption but not check the certificate, in this database's terms.
    fn no_verify_option(&self) -> &'static str {
        match self.kind {
            DbKind::Postgres => trs!(TLS_SET_SSLMODE_REQUIRE),
            DbKind::Mysql => trs!(TLS_SET_SSL_MODE_REQUIRED),
            DbKind::Mongodb => trs!(TLS_CHECK_ALLOW_INVALID_CERTIFICATES_RISKY),
            _ => trs!(TLS_CHECK_SKIP_CERTIFICATE_VERIFICATION_RISKY),
        }
    }

    /// How to check the CA but not the host name, if the database has such a mode.
    fn no_hostname_option(&self) -> Option<&'static str> {
        match self.kind {
            DbKind::Postgres => Some(trs!(TLS_SET_SSLMODE_VERIFY_CA)),
            DbKind::Mysql => Some(trs!(TLS_SET_SSL_MODE_VERIFY_CA)),
            _ => None,
        }
    }
}

/// rustls client config for `settings`. `Disable` is treated like `Require` (callers do not ask
/// for a config when TLS is off).
pub fn client_config(settings: TlsSettings<'_>) -> DbResult<Arc<ClientConfig>> {
    let provider = crypto();
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| DbError::internal(tr!(TLS_TLS_SETUP_FAILED_E, e)))?;
    let builder = if settings.mode.verifies_chain() {
        let roots = Arc::new(root_store(settings.files.ca_file.as_deref())?);
        let webpki = WebPkiServerVerifier::builder_with_provider(roots, provider.clone())
            .build()
            .map_err(|e| DbError::internal(tr!(TLS_TLS_SETUP_FAILED_E, e)))?;
        if settings.mode == SslMode::VerifyFull {
            builder.with_webpki_verifier(webpki)
        } else {
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(ChainOnly(webpki)))
        }
    } else {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify(provider)))
    };
    let config = match client_identity(settings.files, settings.key_passphrase)? {
        Some((certs, key)) => builder.with_client_auth_cert(certs, key).map_err(|e| {
            DbError::config(tr!(TLS_CLIENT_CERTIFICATE_PRIVATE_KEY_CANT, e))
                .with_hint(trs!(TLS_CHECK_PRIVATE_KEY_BELONGS_CERTIFICATE))
                .with_code(code::FILE)
        })?,
        None => builder.with_no_client_auth(),
    };
    Ok(Arc::new(config))
}

/// Name to verify the certificate against (`[::1]` → `::1`).
pub fn server_name(host: &str) -> DbResult<ServerName<'static>> {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    ServerName::try_from(host.to_owned())
        .map_err(|_| DbError::config(tr!(TLS_HOST_ISNT_VALID_HOST_NAME, host)))
}

/// TLS handshake on `stream`, with errors explained.
pub async fn connect<S>(
    stream: S,
    host: &str,
    config: Arc<ClientConfig>,
    settings: TlsSettings<'_>,
) -> DbResult<TlsStream<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let name = server_name(host)?;
    tokio_rustls::TlsConnector::from(config)
        .connect(name, stream)
        .await
        .map_err(|e| {
            explain(&e, host, settings).unwrap_or_else(|| {
                DbError::connection(trs!(TLS_TLS_HANDSHAKE_FAILED))
                    .with_detail(e.to_string())
                    .with_hint(trs!(TLS_SERVER_CLOSED_CONNECTION_DURING_TLS))
                    .with_code(code::NOT_TLS)
            })
        })
}

// ---------------------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------------------

/// One `-----BEGIN <label>-----` block.
struct PemBlock {
    label: String,
    der: Vec<u8>,
    /// Old OpenSSL encryption (`Proc-Type: 4,ENCRYPTED` headers).
    legacy_encrypted: bool,
}

fn pem_blocks(text: &str) -> Vec<PemBlock> {
    let mut out = Vec::new();
    let mut current: Option<(String, String, bool)> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(label) = line
            .strip_prefix("-----BEGIN ")
            .and_then(|l| l.strip_suffix("-----"))
        {
            current = Some((label.to_owned(), String::new(), false));
        } else if line.starts_with("-----END ") {
            if let Some((label, body, legacy)) = current.take() {
                if let Ok(der) = data_encoding::BASE64.decode(body.as_bytes()) {
                    out.push(PemBlock {
                        label,
                        der,
                        legacy_encrypted: legacy,
                    });
                }
            }
        } else if let Some((_, body, legacy)) = current.as_mut() {
            if line.contains(':') {
                // RFC 1421 headers of the old encrypted format.
                if line.starts_with("Proc-Type:") && line.contains("ENCRYPTED") {
                    *legacy = true;
                }
            } else {
                body.push_str(line);
            }
        }
    }
    out
}

fn read_file(path: &str, what: &str) -> DbResult<String> {
    let p = Path::new(path);
    let bytes = crate::platform::read_file(p).map_err(|e| {
        let msg = if e.kind() == std::io::ErrorKind::NotFound {
            tr!(TLS_WHAT_FILE_NOT_FOUND_PATH, what, path)
        } else {
            tr!(TLS_CANT_READ_WHAT_FILE_PATH, what, path, e)
        };
        DbError::config(msg).with_code(code::FILE)
    })?;
    String::from_utf8(bytes).map_err(|_| {
        DbError::config(tr!(TLS_WHAT_FILE_ISNT_PEM_FORMAT, what, path))
            .with_hint(trs!(TLS_TEXT_FILE_STARTING_BEGIN_NEEDED))
            .with_code(code::FILE)
    })
}

fn certificates(path: &str, what: &str) -> DbResult<Vec<CertificateDer<'static>>> {
    let certs: Vec<_> = pem_blocks(&read_file(path, what)?)
        .into_iter()
        .filter(|b| b.label == "CERTIFICATE" || b.label == "TRUSTED CERTIFICATE")
        .map(|b| CertificateDer::from(b.der))
        .collect();
    if certs.is_empty() {
        return Err(
            DbError::config(tr!(TLS_NO_CERTIFICATE_WHAT_FILE_PATH, what, path))
                .with_code(code::FILE),
        );
    }
    Ok(certs)
}

fn root_store(ca_file: Option<&str>) -> DbResult<RootCertStore> {
    let mut store = RootCertStore::empty();
    match ca_file {
        Some(path) => {
            for cert in certificates(path, trs!(TLS_CA_CERTIFICATE))? {
                store.add(cert).map_err(|e| {
                    DbError::config(tr!(TLS_INVALID_CA_CERTIFICATE_E, e)).with_code(code::FILE)
                })?;
            }
        }
        None => store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    }
    Ok(store)
}

/// Client certificate chain and key. MongoDB keeps both in one file: without a key file the
/// key is read from the certificate file.
fn client_identity(
    files: &TlsFiles,
    passphrase: Option<&str>,
) -> DbResult<Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>> {
    match (&files.cert_file, &files.key_file) {
        (None, None) => Ok(None),
        (None, Some(_)) => {
            Err(DbError::config(trs!(TLS_CLIENT_PRIVATE_KEY_WAS_CHOSEN)).with_code(code::FILE))
        }
        (Some(cert), key) => {
            let certs = certificates(cert, trs!(TLS_CLIENT_CERTIFICATE))?;
            let key = private_key(key.as_deref().unwrap_or(cert), passphrase)?;
            Ok(Some((certs, key)))
        }
    }
}

/// Reads a private key: PKCS#1 / PKCS#8 / SEC1 PEM, or encrypted PKCS#8 with `passphrase`.
pub fn private_key(path: &str, passphrase: Option<&str>) -> DbResult<PrivateKeyDer<'static>> {
    let blocks = pem_blocks(&read_file(path, trs!(TLS_CLIENT_PRIVATE_KEY))?);
    let Some(block) = blocks.into_iter().find(|b| {
        matches!(
            b.label.as_str(),
            "PRIVATE KEY" | "RSA PRIVATE KEY" | "EC PRIVATE KEY" | "ENCRYPTED PRIVATE KEY"
        )
    }) else {
        return Err(DbError::config(tr!(TLS_NO_PRIVATE_KEY_FILE_PATH, path)).with_code(code::FILE));
    };
    if block.legacy_encrypted {
        return Err(DbError::config(trs!(TLS_OLD_STYLE_ENCRYPTED_PEM_PRIVATE))
            .with_hint(tr!(TLS_CONVERT_ENCRYPTED_PKCS_8_OPENSSL, path))
            .with_code(code::FILE));
    }
    match block.label.as_str() {
        "RSA PRIVATE KEY" => Ok(PrivatePkcs1KeyDer::from(block.der).into()),
        "EC PRIVATE KEY" => Ok(PrivateSec1KeyDer::from(block.der).into()),
        "PRIVATE KEY" => Ok(PrivatePkcs8KeyDer::from(block.der).into()),
        _ => {
            let Some(pass) = passphrase.filter(|p| !p.is_empty()) else {
                return Err(DbError::config(trs!(TLS_CLIENT_PRIVATE_KEY_HAS_PASSPHRASE))
                    .with_code(code::KEY_PASSPHRASE));
            };
            let info =
                pkcs8::EncryptedPrivateKeyInfoRef::try_from(block.der.as_slice()).map_err(|e| {
                    DbError::config(tr!(TLS_INVALID_ENCRYPTED_PRIVATE_KEY_E, e))
                        .with_code(code::FILE)
                })?;
            let doc = info.decrypt(pass.as_bytes()).map_err(|_| {
                DbError::config(trs!(TLS_WRONG_PASSPHRASE_CLIENT_PRIVATE_KEY))
                    .with_code(code::KEY_PASSPHRASE)
            })?;
            Ok(PrivatePkcs8KeyDer::from(doc.as_bytes().to_vec()).into())
        }
    }
}

/// The key as unencrypted PEM text (for drivers that take key bytes, not a rustls config).
pub fn private_key_pem(path: &str, passphrase: Option<&str>) -> DbResult<String> {
    let (label, der) = match private_key(path, passphrase)? {
        PrivateKeyDer::Pkcs1(k) => ("RSA PRIVATE KEY", k.secret_pkcs1_der().to_vec()),
        PrivateKeyDer::Sec1(k) => ("EC PRIVATE KEY", k.secret_sec1_der().to_vec()),
        PrivateKeyDer::Pkcs8(k) => ("PRIVATE KEY", k.secret_pkcs8_der().to_vec()),
        _ => {
            return Err(
                DbError::config(trs!(TLS_UNSUPPORTED_PRIVATE_KEY_FORMAT)).with_code(code::FILE)
            )
        }
    };
    let b64 = data_encoding::BASE64.encode(&der);
    let mut pem = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        pem.push('\n');
    }
    pem.push_str(&format!("-----END {label}-----\n"));
    Ok(pem)
}

/// Checks that the configured files can be read (fails fast with a clear message).
pub fn check_files(settings: TlsSettings<'_>) -> DbResult<()> {
    if let Some(ca) = &settings.files.ca_file {
        certificates(ca, trs!(TLS_CA_CERTIFICATE))?;
    }
    client_identity(settings.files, settings.key_passphrase)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Verifiers
// ---------------------------------------------------------------------------------------

/// `prefer` / `require`: any certificate (the handshake signature is still checked).
#[derive(Debug)]
struct NoVerify(Arc<CryptoProvider>);

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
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
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// `verify-ca`: the chain must lead to the CA; the host name is not checked.
#[derive(Debug)]
struct ChainOnly(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for ChainOnly {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        // webpki checks the chain first and the name last, so a name error means the chain
        // was fine.
        match self
            .0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp, now)
        {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

// ---------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------

/// The first rustls error in `err`'s source chain (also inside `io::Error`s).
pub fn find_rustls_error<'a>(
    err: &'a (dyn std::error::Error + 'static),
) -> Option<&'a rustls::Error> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(r) = e.downcast_ref::<rustls::Error>() {
            return Some(r);
        }
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            if let Some(inner) = io.get_ref() {
                if let Some(r) = inner.downcast_ref::<rustls::Error>() {
                    return Some(r);
                }
                if let Some(r) = find_rustls_error(inner) {
                    return Some(r);
                }
            }
        }
        cur = e.source();
    }
    None
}

/// A readable [`DbError`] when `err` (or anything in its source chain) is a TLS error.
pub fn explain(
    err: &(dyn std::error::Error + 'static),
    host: &str,
    settings: TlsSettings<'_>,
) -> Option<DbError> {
    find_rustls_error(err).map(|e| describe(e, host, settings))
}

fn hostname_hint(settings: TlsSettings<'_>) -> String {
    match settings.no_hostname_option() {
        Some(opt) => tr!(TLS_CHANGE_HOST_UNDER_GENERAL_NAME_CERTIFICATE, opt),
        None => trs!(TLS_CHANGE_HOST_UNDER_GENERAL_NAME).into(),
    }
}

/// Says what a rustls error means for the user.
pub fn describe(e: &rustls::Error, host: &str, settings: TlsSettings<'_>) -> DbError {
    use rustls::Error as E;
    let has_ca = settings.files.ca_file.is_some();
    let (message, hint, c): (String, Option<String>, &str) = match e {
        E::InvalidCertificate(cert) => match cert {
            CertificateError::UnknownIssuer => {
                if has_ca {
                    (
                        trs!(TLS_SERVER_CERTIFICATE_WASNT_ISSUED_CHOSEN).into(),
                        Some(trs!(TLS_MAKE_SURE_CHOSE_CA_ISSUED).into()),
                        code::UNKNOWN_CA,
                    )
                } else {
                    (
                        trs!(TLS_SERVER_CERTIFICATES_ISSUER_ISNT_TRUSTED).into(),
                        Some(tr!(
                            TLS_SELF_SIGNED_CERTIFICATE_ONE_PRIVATE,
                            settings = settings.no_verify_option()
                        )),
                        code::UNKNOWN_CA,
                    )
                }
            }
            CertificateError::NotValidForNameContext {
                expected,
                presented,
            } => (
                tr!(
                    TLS_HOST_NAME_MISMATCH_CERTIFICATE_PRESENTED,
                    presented = if presented.is_empty() {
                        trs!(TLS_NO_SUBJECTALTNAME_SUFFIX).to_owned()
                    } else {
                        presented
                            .iter()
                            .map(|p| clean_name(p))
                            .collect::<Vec<_>>()
                            .join(trs!(TLS_LIST_SEP))
                    },
                    expected = expected.to_str()
                ),
                Some(hostname_hint(settings)),
                code::HOSTNAME,
            ),
            CertificateError::NotValidForName => (
                tr!(TLS_HOST_NAME_MISMATCH_CERTIFICATE_ISNT, host),
                Some(hostname_hint(settings)),
                code::HOSTNAME,
            ),
            CertificateError::Expired | CertificateError::ExpiredContext { .. } => (
                trs!(TLS_SERVER_CERTIFICATE_HAS_EXPIRED).into(),
                Some(trs!(TLS_ASK_SERVER_ADMINISTRATOR_RENEW_CERTIFICATE).into()),
                code::EXPIRED,
            ),
            CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => (
                trs!(TLS_SERVER_CERTIFICATE_ISNT_VALID_YET).into(),
                Some(trs!(TLS_CHECK_COMPUTERS_DATE_TIME).into()),
                code::NOT_YET_VALID,
            ),
            CertificateError::Revoked => (
                trs!(TLS_SERVER_CERTIFICATE_HAS_BEEN_REVOKED).into(),
                None,
                code::INVALID_CERT,
            ),
            CertificateError::InvalidPurpose | CertificateError::InvalidPurposeContext { .. } => (
                trs!(TLS_SERVER_CERTIFICATE_HAS_WRONG_PURPOSE).into(),
                None,
                code::INVALID_CERT,
            ),
            other => (
                tr!(TLS_INVALID_SERVER_CERTIFICATE_OTHER, other),
                None,
                code::INVALID_CERT,
            ),
        },
        E::NoCertificatesPresented => (
            trs!(TLS_SERVER_DIDNT_PRESENT_CERTIFICATE).into(),
            None,
            code::INVALID_CERT,
        ),
        E::AlertReceived(alert) => match alert {
            AlertDescription::CertificateRequired => (
                trs!(TLS_SERVER_REQUIRES_CLIENT_CERTIFICATE).into(),
                Some(trs!(TLS_CHOOSE_CLIENT_CERTIFICATE_PRIVATE_KEY).into()),
                code::CLIENT_CERT_REQUIRED,
            ),
            AlertDescription::HandshakeFailure if !settings.has_client_cert() => (
                trs!(TLS_SERVER_REJECTED_TLS_HANDSHAKE_MAY).into(),
                Some(trs!(TLS_CHOOSE_CLIENT_CERTIFICATE_PRIVATE_KEY).into()),
                code::CLIENT_CERT_REQUIRED,
            ),
            AlertDescription::BadCertificate
            | AlertDescription::UnknownCA
            | AlertDescription::CertificateUnknown
            | AlertDescription::UnsupportedCertificate
            | AlertDescription::AccessDenied
            | AlertDescription::DecryptError
                if settings.has_client_cert() =>
            {
                (
                    trs!(TLS_SERVER_DOESNT_ACCEPT_CLIENT_CERTIFICATE).into(),
                    Some(trs!(TLS_CERTIFICATE_ISNT_ISSUED_CA_SERVER).into()),
                    code::CLIENT_CERT_REJECTED,
                )
            }
            AlertDescription::CertificateExpired if settings.has_client_cert() => (
                trs!(TLS_CLIENT_CERTIFICATE_HAS_EXPIRED).into(),
                None,
                code::CLIENT_CERT_REJECTED,
            ),
            AlertDescription::ProtocolVersion | AlertDescription::InsufficientSecurity => (
                trs!(TLS_TLS_VERSION_CIPHER_ISNT_COMPATIBLE).into(),
                Some(trs!(TLS_SERVER_MAY_SUPPORT_ONLY_TLS).into()),
                code::HANDSHAKE,
            ),
            other => (
                tr!(
                    TLS_SERVER_ABORTED_TLS_HANDSHAKE_OTHER,
                    other = format!("{:?}", other)
                ),
                None,
                code::HANDSHAKE,
            ),
        },
        E::PeerIncompatible(p) => (
            trs!(TLS_TLS_VERSION_CIPHER_ISNT_COMPATIBLE).into(),
            Some(format!("{p:?}")),
            code::HANDSHAKE,
        ),
        E::InvalidMessage(_)
        | E::InappropriateMessage { .. }
        | E::InappropriateHandshakeMessage { .. } => (
            trs!(TLS_SERVER_DIDNT_RETURN_TLS_DATA).into(),
            Some(trs!(TLS_TLS_MAY_NOT_ENABLED_PORT).into()),
            code::NOT_TLS,
        ),
        other => (
            tr!(TLS_TLS_HANDSHAKE_FAILED_OTHER, other),
            None,
            code::HANDSHAKE,
        ),
    };
    let mut err = DbError::new(ErrorKind::Connection, message)
        .with_detail(e.to_string())
        .with_code(c);
    err.hint = hint;
    err
}

/// `DnsName("db.example.com")` / `IpAddress(10.0.0.1)` (how webpki lists certificate names)
/// → `db.example.com` / `10.0.0.1`.
pub fn clean_name(presented: &str) -> String {
    if let Some(inner) = presented
        .strip_prefix("DnsName(\"")
        .and_then(|r| r.strip_suffix("\")"))
    {
        return inner.to_owned();
    }
    if let Some(inner) = presented
        .strip_prefix("IpAddress(")
        .and_then(|r| r.strip_suffix(')'))
    {
        return inner.to_owned();
    }
    presented.to_owned()
}

/// Names a server certificate is valid for, when `err` is a host name mismatch.
pub fn presented_names(err: &(dyn std::error::Error + 'static)) -> Option<Vec<String>> {
    match find_rustls_error(err)? {
        rustls::Error::InvalidCertificate(CertificateError::NotValidForNameContext {
            presented,
            ..
        }) => Some(presented.iter().map(|p| clean_name(p)).collect()),
        _ => None,
    }
}

pub fn is_tls_code(code: Option<&str>) -> bool {
    code.is_some_and(|c| c.starts_with("TLS_"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(files: &TlsFiles) -> TlsSettings<'_> {
        TlsSettings {
            kind: DbKind::Postgres,
            mode: SslMode::VerifyFull,
            files,
            key_passphrase: None,
        }
    }

    #[test]
    fn errors_in_words() {
        let none = TlsFiles::default();
        let with_ca = TlsFiles {
            ca_file: Some("/ca.pem".into()),
            ..Default::default()
        };
        let unknown = rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer);
        assert!(describe(&unknown, "h", settings(&with_ca))
            .message
            .contains("CA 证书不对"));
        assert_eq!(
            describe(&unknown, "h", settings(&none)).code.as_deref(),
            Some(code::UNKNOWN_CA)
        );

        let name = rustls::Error::InvalidCertificate(CertificateError::NotValidForNameContext {
            expected: ServerName::try_from("127.0.0.1").unwrap(),
            presented: vec![
                "DnsName(\"localhost\")".into(),
                "IpAddress(10.0.0.1)".into(),
            ],
        });
        let e = describe(&name, "127.0.0.1", settings(&with_ca));
        assert_eq!(e.code.as_deref(), Some(code::HOSTNAME));
        assert_eq!(
            e.message,
            "主机名不匹配：证书适用于 localhost、10.0.0.1，连接用的是 127.0.0.1"
        );

        let expired = rustls::Error::InvalidCertificate(CertificateError::Expired);
        assert_eq!(
            describe(&expired, "h", settings(&none)).code.as_deref(),
            Some(code::EXPIRED)
        );

        let required = rustls::Error::AlertReceived(AlertDescription::CertificateRequired);
        assert_eq!(
            describe(&required, "h", settings(&none)).code.as_deref(),
            Some(code::CLIENT_CERT_REQUIRED)
        );

        // Found inside an io::Error inside another error.
        let io = std::io::Error::new(std::io::ErrorKind::InvalidData, expired);
        let wrapped = DbErrorWrapper(io);
        assert!(find_rustls_error(&wrapped).is_some());
    }

    #[test]
    fn hints_name_the_options_of_each_database() {
        let none = TlsFiles::default();
        let with_ca = TlsFiles {
            ca_file: Some("/ca.pem".into()),
            ..Default::default()
        };
        let hint = |kind, files, e: &rustls::Error| {
            describe(
                e,
                "h",
                TlsSettings {
                    kind,
                    ..settings(files)
                },
            )
            .hint
            .unwrap_or_default()
        };
        let unknown = rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer);
        assert!(hint(DbKind::Postgres, &none, &unknown).contains("sslmode 改成 require"));
        assert!(hint(DbKind::Mysql, &none, &unknown).contains("REQUIRED"));
        assert!(hint(DbKind::Mongodb, &none, &unknown).contains("允许无效证书"));
        assert!(hint(DbKind::Redis, &none, &unknown).contains("跳过证书校验"));

        let name = rustls::Error::InvalidCertificate(CertificateError::NotValidForName);
        assert!(hint(DbKind::Postgres, &with_ca, &name).contains("verify-ca"));
        assert!(hint(DbKind::Mysql, &with_ca, &name).contains("VERIFY_CA"));
        // MongoDB / Redis have no "CA only" mode: no such advice.
        assert!(!hint(DbKind::Redis, &with_ca, &name).contains("VERIFY_CA"));
        assert!(!hint(DbKind::Mongodb, &with_ca, &name).contains("verify-ca"));
    }

    #[derive(Debug)]
    struct DbErrorWrapper(std::io::Error);
    impl std::fmt::Display for DbErrorWrapper {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "wrapped")
        }
    }
    impl std::error::Error for DbErrorWrapper {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn pem_parsing() {
        let text = concat!(
            "junk\n-----BEGIN CERTIFICATE-----\nAAEC\n-----END CERTIFICATE-----\n",
            "-----BEGIN RSA PRIVATE",
            " KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,00\n\nAAEC\n-----END RSA PRIVATE",
            " KEY-----\n",
        );
        let blocks = pem_blocks(text);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].label, "CERTIFICATE");
        assert_eq!(blocks[0].der, vec![0, 1, 2]);
        assert!(!blocks[0].legacy_encrypted);
        assert!(blocks[1].legacy_encrypted);
    }

    #[test]
    fn missing_files_are_config_errors() {
        let files = TlsFiles {
            ca_file: Some("/nonexistent/ca.pem".into()),
            ..Default::default()
        };
        let err = client_config(settings(&files)).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Config);
        assert!(err.message.contains("找不到CA 证书文件"), "{}", err.message);
        let only_key = TlsFiles {
            key_file: Some("/k".into()),
            ..Default::default()
        };
        assert!(check_files(settings(&only_key)).is_err());
    }
}
