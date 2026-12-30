//! Reads the certificate of a TLS Secret and checks it with the library the
//! proxy serves it with, so a Secret that passes here loads there.

use k8s_openapi::api::core::v1::Secret;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use windgap_core::Tls;

pub const CERTIFICATE_KEY: &str = "tls.crt";
pub const PRIVATE_KEY_KEY: &str = "tls.key";

/// The error says what is wrong, for the listener's status. It never quotes
/// the Secret's content.
pub fn parse(secret: &Secret) -> Result<Tls, String> {
    let field = |key: &str| {
        let bytes = secret.data.as_ref().and_then(|d| d.get(key)).ok_or_else(|| format!("{key} is missing"))?;
        String::from_utf8(bytes.0.clone()).map_err(|_| format!("{key} is not PEM"))
    };
    let tls = Tls { certificate: field(CERTIFICATE_KEY)?.into(), private_key: field(PRIVATE_KEY_KEY)?.into() };
    check(&tls)?;
    Ok(tls)
}

fn check(tls: &Tls) -> Result<(), String> {
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(tls.certificate.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|_| format!("{CERTIFICATE_KEY} is not valid PEM"))?;
    if chain.is_empty() {
        return Err(format!("{CERTIFICATE_KEY} holds no certificate"));
    }
    let key = PrivateKeyDer::from_pem_slice(tls.private_key.as_bytes())
        .map_err(|_| format!("{PRIVATE_KEY_KEY} holds no private key"))?;
    let key = rustls::crypto::ring::sign::any_supported_type(&key)
        .map_err(|error| format!("{PRIVATE_KEY_KEY} cannot be used: {error}"))?;
    match CertifiedKey::new(chain, key).keys_match() {
        // Some key types cannot be compared. The proxy accepts those too.
        Ok(()) | Err(rustls::Error::InconsistentKeys(rustls::InconsistentKeys::Unknown)) => Ok(()),
        Err(error) => Err(format!("the certificate and key do not fit: {error}")),
    }
}

#[cfg(test)]
pub mod tests {
    use k8s_openapi::ByteString;

    use super::*;

    /// A self-signed certificate and its key, made for the test run.
    pub fn self_signed(hostname: &str) -> (String, String) {
        let made = rcgen::generate_simple_self_signed(vec![hostname.to_string()]).expect("test certificate");
        (made.cert.pem(), made.signing_key.serialize_pem())
    }

    pub fn secret(namespace: &str, name: &str, certificate: &str, private_key: &str) -> Secret {
        Secret {
            metadata: kube::api::ObjectMeta {
                name: Some(name.into()),
                namespace: Some(namespace.into()),
                ..Default::default()
            },
            type_: Some("kubernetes.io/tls".into()),
            data: Some(
                [
                    (CERTIFICATE_KEY.to_string(), ByteString(certificate.as_bytes().to_vec())),
                    (PRIVATE_KEY_KEY.to_string(), ByteString(private_key.as_bytes().to_vec())),
                ]
                .into(),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn a_matching_pair_is_accepted() {
        let (certificate, key) = self_signed("example.org");
        let tls = parse(&secret("default", "cert", &certificate, &key)).unwrap();
        assert_eq!(&*tls.certificate, certificate);
    }

    #[test]
    fn broken_secrets_are_rejected() {
        let (certificate, key) = self_signed("example.org");
        let (_, other_key) = self_signed("example.org");
        assert!(parse(&secret("default", "cert", "Hello world\n", "Hello world\n")).is_err());
        assert!(parse(&secret("default", "cert", &certificate, "Hello world\n")).is_err());
        assert!(parse(&secret("default", "cert", &certificate, &other_key)).is_err());
        assert!(parse(&Secret::default()).is_err());
        // The error must not carry key material.
        let error = parse(&secret("default", "cert", &key, &key)).unwrap_err();
        assert!(!error.contains("PRIVATE"), "{error}");
    }
}
