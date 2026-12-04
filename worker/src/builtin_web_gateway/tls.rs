use crate::tushare_oauth::{Diagnostic, ProviderTrace};
use reqwest::{Certificate, Client};
use rustls::CertificateError;
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    fs,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    time::Duration,
};

const ACCOUNT_ORIGIN: &str = "https://localhost:19443";
const MAX_CA_BYTES: u64 = 64 * 1024;

pub(super) fn client(origin: &str) -> Result<Client, &'static str> {
    let mut builder = Client::builder()
        .no_proxy()
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45));
    if origin.trim_end_matches('/') == ACCOUNT_ORIGIN {
        let path = std::env::var_os("YIJIE_WEB_ACCOUNT_CA_PATH").ok_or("ca_path_missing")?;
        let pin = std::env::var("YIJIE_WEB_ACCOUNT_CA_SHA256").map_err(|_| "ca_pin_missing")?;
        let root = pinned_root(Path::new(&path), &pin)?;
        // Other worker dependencies also enable native-tls. The account API requires TLS 1.3.
        builder = builder
            .use_rustls_tls()
            .min_tls_version(reqwest::tls::Version::TLS_1_3)
            .tls_built_in_root_certs(false)
            .add_root_certificate(root);
    }
    builder.build().map_err(|_| "tls_client_configuration")
}

fn pinned_root(path: &Path, pin: &str) -> Result<Certificate, &'static str> {
    if !path.is_absolute() {
        return Err("ca_path_invalid");
    }
    let before = fs::symlink_metadata(path).map_err(|_| "ca_file_unavailable")?;
    if !before.is_file() {
        return Err("ca_not_regular_file");
    }
    let file = fs::File::open(path).map_err(|_| "ca_file_unavailable")?;
    let meta = file.metadata().map_err(|_| "ca_file_unavailable")?;
    if !meta.is_file() || meta.dev() != before.dev() || meta.ino() != before.ino() {
        return Err("ca_file_changed");
    }
    if !matches!(meta.mode() & 0o777, 0o400 | 0o600) {
        return Err("ca_file_permissions");
    }
    if !(1..=MAX_CA_BYTES).contains(&meta.len()) {
        return Err("ca_file_size");
    }
    let mut pem = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_CA_BYTES + 1)
        .read_to_end(&mut pem)
        .map_err(|_| "ca_file_unavailable")?;
    if pem.len() as u64 != meta.len() {
        return Err("ca_file_changed");
    }
    if pin.len() != 64
        || !pin
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("ca_pin_invalid");
    }
    if format!("{:x}", Sha256::digest(&pem)) != pin {
        return Err("ca_pin_mismatch");
    }
    let text = std::str::from_utf8(&pem).map_err(|_| "ca_pem_invalid")?;
    if text.matches("-----BEGIN CERTIFICATE-----").count() != 1
        || text.matches("-----END CERTIFICATE-----").count() != 1
        || text.contains("PRIVATE KEY")
    {
        return Err("ca_pem_invalid");
    }
    let mut certs = Certificate::from_pem_bundle(&pem).map_err(|_| "ca_pem_invalid")?;
    if certs.len() != 1 {
        return Err("ca_pem_invalid");
    }
    Ok(certs.remove(0))
}

pub(super) fn peer_failure(mut err: &(dyn Error + 'static)) -> Option<&'static str> {
    loop {
        // hyper-rustls can wrap tokio-rustls's io::Error in another io::Error.
        // io::Error::source skips the contained error itself.
        if let Some(inner) = err.downcast_ref::<io::Error>().and_then(io::Error::get_ref) {
            err = inner;
            continue;
        }
        if let Some(rustls::Error::InvalidCertificate(reason)) = err.downcast_ref::<rustls::Error>()
        {
            return Some(match reason {
                CertificateError::UnknownIssuer => "unknown_issuer",
                CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
                    "certificate_expired"
                }
                CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
                    "certificate_not_yet_valid"
                }
                CertificateError::NotValidForName
                | CertificateError::NotValidForNameContext { .. } => "hostname_mismatch",
                CertificateError::Revoked => "certificate_revoked",
                CertificateError::BadSignature => "invalid_signature",
                CertificateError::BadEncoding => "invalid_certificate_encoding",
                CertificateError::InvalidPurpose
                | CertificateError::InvalidPurposeContext { .. } => "invalid_certificate_purpose",
                _ => "certificate_verification_failed",
            });
        }
        err = err.source()?;
    }
}

pub(super) fn record(operation: &str, reason: &'static str) {
    Diagnostic::for_provider(operation, "kimi-web", ProviderTrace::Call)
        .web_tls_failure(operation, reason);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certificate_reasons_survive_io_wrapping() {
        for (cause, reason) in [
            (CertificateError::UnknownIssuer, "unknown_issuer"),
            (CertificateError::Expired, "certificate_expired"),
            (CertificateError::NotValidForName, "hostname_mismatch"),
        ] {
            let err = io::Error::new(
                io::ErrorKind::InvalidData,
                rustls::Error::InvalidCertificate(cause),
            );
            assert_eq!(peer_failure(&err), Some(reason));
            assert_eq!(peer_failure(&io::Error::other(err)), Some(reason));
        }
        assert_eq!(
            peer_failure(&io::Error::from(io::ErrorKind::TimedOut)),
            None
        );
    }

    #[tokio::test]
    #[ignore = "requires the signed local account API, its operator pin and an isolated diagnostic home"]
    async fn account_api_readiness_and_certificate_diagnostic() {
        let url = format!("{ACCOUNT_ORIGIN}/ready");
        let response = client(ACCOUNT_ORIGIN)
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);

        // Compare the same healthy endpoint with the public root store.
        let public_roots = Client::builder()
            .use_rustls_tls()
            .tls_built_in_root_certs(false)
            .tls_built_in_webpki_certs(true)
            .no_proxy()
            .build()
            .unwrap();
        let operation = uuid::Uuid::now_v7().to_string();
        let response = super::super::exchange(
            public_roots.get(url),
            &tokio_util::sync::CancellationToken::new(),
            Duration::from_secs(5),
            &operation,
        )
        .await;
        assert!(response.is_err());
        let log = crate::tushare_oauth::validate_library_home()
            .unwrap()
            .join("diagnostics/provider")
            .join(format!("{operation}.jsonl"));
        let record: serde_json::Value =
            serde_json::from_str(fs::read_to_string(log).unwrap().trim()).unwrap();
        assert_eq!(record["operationId"], operation);
        assert_eq!(record["reason"], "unknown_issuer");
        assert_eq!(record["stage"], "web_gateway_tls");
    }
}
