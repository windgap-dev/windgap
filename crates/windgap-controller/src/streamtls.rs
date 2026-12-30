//! The certificate of the config stream.
//!
//! The stream carries the private keys of the Gateways' certificates, so the
//! controller serves it over TLS. The certificate lives in a Secret in the
//! controller's namespace. By default the controller creates it, with a CA of
//! its own, and renews it; every replica serves with it. The proxies get the
//! CA in their Deployment.

use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use futures::StreamExt;
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::Secret;
use kube::api::{Api, ObjectMeta, PostParams};
use kube::runtime::{WatchStreamExt, watcher};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use time::OffsetDateTime;
use tokio::sync::Notify;

use crate::certificate::{CERTIFICATE_KEY, PRIVATE_KEY_KEY};

const CA_KEY: &str = "ca.crt";
const CA_PRIVATE_KEY_KEY: &str = "ca.key";
/// Unix time at which the CA and the certificate end, and the names the
/// certificate is for. Kept next to them so no certificate has to be parsed.
const CA_EXPIRES: &str = "windgap.dev/ca-expires";
const CERTIFICATE_EXPIRES: &str = "windgap.dev/certificate-expires";
const NAMES: &str = "windgap.dev/certificate-names";

const DAY: i64 = 24 * 60 * 60;
const CA_LIFETIME: i64 = 10 * 365 * DAY;
/// A new CA changes the proxy Deployments, so it is replaced well ahead.
const CA_RENEW_BEFORE: i64 = 365 * DAY;
const CERTIFICATE_LIFETIME: i64 = 90 * DAY;
const CERTIFICATE_RENEW_BEFORE: i64 = 30 * DAY;
const CA_NAME: &str = "windgap config stream CA";

/// What the controller serves the config stream with.
pub struct Material {
    /// PEM of the CA the proxies trust.
    pub ca: String,
    key: Arc<CertifiedKey>,
}

/// The current certificate. Empty until the Secret has been read.
#[derive(Default)]
pub struct StreamTls {
    current: ArcSwapOption<Material>,
    loaded: Notify,
}

impl StreamTls {
    pub fn ca(&self) -> Option<String> {
        self.current.load().as_ref().map(|m| m.ca.clone())
    }

    /// Returns once there is a certificate to serve with.
    pub async fn wait(&self) {
        loop {
            let loaded = self.loaded.notified();
            if self.current.load().is_some() {
                return;
            }
            loaded.await;
        }
    }

    fn set(&self, material: Material) {
        self.current.store(Some(Arc::new(material)));
        self.loaded.notify_waiters();
    }

    /// TLS 1.3 only: both ends are Windgap.
    pub fn server_config(self: &Arc<Self>) -> anyhow::Result<rustls::ServerConfig> {
        let provider = Arc::new(provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Resolver(self.clone())));
        config.alpn_protocols = vec![b"h2".to_vec()];
        Ok(config)
    }
}

/// Serves the certificate of the moment, so a renewal needs no restart.
#[derive(Debug)]
struct Resolver(Arc<StreamTls>);

impl std::fmt::Debug for StreamTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamTls").finish_non_exhaustive()
    }
}

impl ResolvesServerCert for Resolver {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.0.current.load().as_ref().map(|m| m.key.clone())
    }
}

/// The same TLS library and algorithms the proxies use.
#[allow(deprecated, reason = "the proxy's Pingora uses this provider; they move together")]
fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn field(secret: &Secret, key: &str) -> Result<String, String> {
    let bytes = secret.data.as_ref().and_then(|d| d.get(key)).ok_or_else(|| format!("{key} is missing"))?;
    String::from_utf8(bytes.0.clone()).map_err(|_| format!("{key} is not PEM"))
}

fn annotation(secret: &Secret, key: &str) -> Option<String> {
    secret.metadata.annotations.as_ref()?.get(key).cloned()
}

/// Reads the Secret. The error never quotes its content.
fn material(secret: &Secret) -> Result<Material, String> {
    let ca = field(secret, CA_KEY)?;
    let chain: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(field(secret, CERTIFICATE_KEY)?.as_bytes())
            .collect::<Result<_, _>>()
            .map_err(|_| format!("{CERTIFICATE_KEY} is not valid PEM"))?;
    if chain.is_empty() {
        return Err(format!("{CERTIFICATE_KEY} holds no certificate"));
    }
    let key = PrivateKeyDer::from_pem_slice(field(secret, PRIVATE_KEY_KEY)?.as_bytes())
        .map_err(|_| format!("{PRIVATE_KEY_KEY} holds no private key"))?;
    let key = CertifiedKey::from_der(chain, key, &provider())
        .map_err(|error| format!("the certificate and key do not fit: {error}"))?;
    Ok(Material { ca, key: Arc::new(key) })
}

/// Follows the Secret and serves with whatever it holds.
pub fn follow(
    client: kube::Client,
    namespace: &str,
    name: &str,
    tls: Arc<StreamTls>,
    changed: impl Fn() + Send + 'static,
) {
    let api = Api::<Secret>::namespaced(client, namespace);
    let config = watcher::Config::default().fields(&format!("metadata.name={name}"));
    let secret = format!("{namespace}/{name}");
    tokio::spawn(async move {
        let stream = watcher(api, config).default_backoff().applied_objects();
        futures::pin_mut!(stream);
        while let Some(event) = stream.next().await {
            match event.as_ref().map(material) {
                Ok(Ok(material)) => {
                    let new = tls.ca().is_none_or(|ca| ca != material.ca);
                    tls.set(material);
                    tracing::info!(secret, new_ca = new, "loaded the config stream certificate");
                    // The proxies' Deployments carry the CA.
                    changed();
                }
                Ok(Err(error)) => tracing::warn!(secret, error, "the config stream certificate cannot be used"),
                Err(error) => tracing::warn!(secret, %error, "watching the config stream certificate failed, retrying"),
            }
        }
    });
}

/// What a Secret needs to stay usable.
#[derive(Debug, PartialEq)]
enum Renew {
    Nothing,
    /// A new certificate from the CA it has.
    Certificate,
    /// A new CA and certificate.
    Everything,
}

fn plan(secret: Option<&Secret>, names: &[String], now: i64) -> Renew {
    let Some(secret) = secret else { return Renew::Everything };
    let expires = |key: &str| annotation(secret, key).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
    if field(secret, CA_KEY).is_err()
        || field(secret, CA_PRIVATE_KEY_KEY).is_err()
        || expires(CA_EXPIRES) - now < CA_RENEW_BEFORE
    {
        return Renew::Everything;
    }
    if material(secret).is_err()
        || expires(CERTIFICATE_EXPIRES) - now < CERTIFICATE_RENEW_BEFORE
        || annotation(secret, NAMES).as_deref() != Some(&names.join(","))
    {
        return Renew::Certificate;
    }
    Renew::Nothing
}

fn at(unix: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(unix).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

fn ca_params(now: i64) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.distinguished_name.push(DnType::CommonName, CA_NAME);
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    // A little in the past, for clocks that run behind.
    params.not_before = at(now - 300);
    params.not_after = at(now + CA_LIFETIME);
    params
}

/// A CA certificate and its key, both PEM.
fn issue_ca(now: i64) -> Result<(String, String), rcgen::Error> {
    let key = KeyPair::generate()?;
    Ok((ca_params(now).self_signed(&key)?.pem(), key.serialize_pem()))
}

/// A certificate for `names` from the CA with this key, and its key, both PEM.
fn issue_certificate(ca_key: &str, names: &[String], now: i64) -> Result<(String, String), rcgen::Error> {
    // Only the CA's name and key go into what it signs.
    let issuer = Issuer::new(ca_params(now), KeyPair::from_pem(ca_key)?);
    let mut params = CertificateParams::new(names.to_vec())?;
    params.distinguished_name.push(DnType::CommonName, "windgap controller");
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    params.not_before = at(now - 300);
    params.not_after = at(now + CERTIFICATE_LIFETIME);
    let key = KeyPair::generate()?;
    Ok((params.signed_by(&key, &issuer)?.pem(), key.serialize_pem()))
}

/// The Secret as it should be now, or `None` when the one given is fine.
fn renewed(existing: Option<&Secret>, name: &str, names: &[String], now: i64) -> Result<Option<Secret>, rcgen::Error> {
    let renew = plan(existing, names, now);
    let (ca, ca_key, ca_expires) = match (&renew, existing) {
        (Renew::Nothing, _) => return Ok(None),
        (Renew::Certificate, Some(secret)) => (
            field(secret, CA_KEY).unwrap_or_default(),
            field(secret, CA_PRIVATE_KEY_KEY).unwrap_or_default(),
            annotation(secret, CA_EXPIRES).unwrap_or_default(),
        ),
        _ => {
            let (ca, ca_key) = issue_ca(now)?;
            (ca, ca_key, (now + CA_LIFETIME).to_string())
        }
    };
    let (certificate, key) = issue_certificate(&ca_key, names, now)?;
    let data = [(CA_KEY, ca), (CA_PRIVATE_KEY_KEY, ca_key), (CERTIFICATE_KEY, certificate), (PRIVATE_KEY_KEY, key)];
    let annotations = [
        (CA_EXPIRES, ca_expires),
        (CERTIFICATE_EXPIRES, (now + CERTIFICATE_LIFETIME).to_string()),
        (NAMES, names.join(",")),
    ];
    Ok(Some(Secret {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            // A replace of an older version fails instead of undoing a newer one.
            resource_version: existing.and_then(|s| s.metadata.resource_version.clone()),
            annotations: Some(annotations.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
            ..ObjectMeta::default()
        },
        type_: Some("kubernetes.io/tls".into()),
        data: Some(data.into_iter().map(|(k, v)| (k.to_string(), ByteString(v.into_bytes()))).collect()),
        ..Secret::default()
    }))
}

/// Creates the Secret and renews it. Every replica does: a new one must not
/// wait for a leader of an older release that knows nothing of the Secret.
/// When two write at once the API server takes one and the other reads it.
pub fn keep(client: kube::Client, namespace: &str, name: &str, names: Vec<String>) {
    let api = Api::<Secret>::namespaced(client, namespace);
    let name = name.to_string();
    let secret = format!("{namespace}/{name}");
    tokio::spawn(async move {
        loop {
            let wait = match ensure(&api, &name, &names).await {
                Ok(issued) => {
                    if issued {
                        tracing::info!(secret, ?names, "issued the config stream certificate");
                    }
                    // Short, so a deleted Secret is back within the minute.
                    Duration::from_secs(60)
                }
                // Another replica wrote first.
                Err(kube::Error::Api(status)) if status.code == 409 => Duration::from_secs(5),
                Err(error) => {
                    tracing::warn!(secret, %error, "keeping the config stream certificate failed");
                    Duration::from_secs(10)
                }
            };
            tokio::time::sleep(wait).await;
        }
    });
}

async fn ensure(api: &Api<Secret>, name: &str, names: &[String]) -> kube::Result<bool> {
    let existing = api.get_opt(name).await?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let secret = match renewed(existing.as_ref(), name, names, now) {
        Ok(Some(secret)) => secret,
        Ok(None) => return Ok(false),
        Err(error) => {
            tracing::error!(%error, "issuing the config stream certificate failed");
            return Ok(false);
        }
    };
    match existing {
        // Carries the version it was read at: a newer one is not overwritten.
        Some(_) => api.replace(name, &PostParams::default(), &secret).await?,
        None => api.create(&PostParams::default(), &secret).await?,
    };
    Ok(true)
}

#[cfg(test)]
mod tests {
    use rustls::pki_types::ServerName;

    use super::*;

    /// The handshakes check validity against the real clock.
    fn now() -> i64 {
        OffsetDateTime::now_utc().unix_timestamp()
    }

    fn names() -> Vec<String> {
        vec!["windgap.windgap-system.svc".to_string()]
    }

    /// A TLS 1.3 handshake in memory, the client trusting only `ca`.
    fn handshake(tls: &Arc<StreamTls>, ca: &str, server_name: &str) -> Result<(), rustls::Error> {
        let mut roots = rustls::RootCertStore::empty();
        for certificate in CertificateDer::pem_slice_iter(ca.as_bytes()) {
            roots.add(certificate.unwrap()).unwrap();
        }
        let provider = Arc::new(provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = ServerName::try_from(server_name.to_string()).unwrap();
        let mut client = rustls::ClientConnection::new(Arc::new(config), name)?;
        let mut server = rustls::ServerConnection::new(Arc::new(tls.server_config().unwrap()))?;
        // Enough rounds for the handshake, however it goes.
        for _ in 0..10 {
            let mut wire = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut wire).unwrap();
            }
            if !wire.is_empty() {
                server.read_tls(&mut wire.as_slice()).unwrap();
                server.process_new_packets()?;
            }
            let mut wire = Vec::new();
            while server.wants_write() {
                server.write_tls(&mut wire).unwrap();
            }
            if !wire.is_empty() {
                client.read_tls(&mut wire.as_slice()).unwrap();
                client.process_new_packets()?;
            }
        }
        assert!(!client.is_handshaking() && !server.is_handshaking());
        Ok(())
    }

    #[test]
    fn a_proxy_that_trusts_the_ca_accepts_the_certificate() {
        let secret = renewed(None, "tls", &names(), now()).unwrap().unwrap();
        let tls = Arc::new(StreamTls::default());
        assert!(tls.ca().is_none());
        tls.set(material(&secret).unwrap());
        let ca = tls.ca().unwrap();

        handshake(&tls, &ca, "windgap.windgap-system.svc").unwrap();
        // Another name, and another CA, are refused.
        assert!(handshake(&tls, &ca, "other.windgap-system.svc").is_err());
        let (other_ca, _) = issue_ca(now()).unwrap();
        assert!(handshake(&tls, &other_ca, "windgap.windgap-system.svc").is_err());
    }

    #[test]
    fn the_certificate_is_renewed_before_it_ends_and_the_ca_is_kept() {
        // Issued long enough ago to be due now.
        let issued = now() - (CERTIFICATE_LIFETIME - CERTIFICATE_RENEW_BEFORE) - 1;
        let first = renewed(None, "tls", &names(), issued).unwrap().unwrap();
        assert_eq!(plan(Some(&first), &names(), issued), Renew::Nothing);
        assert!(renewed(Some(&first), "tls", &names(), issued + DAY).unwrap().is_none());

        assert_eq!(plan(Some(&first), &names(), now()), Renew::Certificate);
        let second = renewed(Some(&first), "tls", &names(), now()).unwrap().unwrap();
        assert_eq!(field(&second, CA_KEY), field(&first, CA_KEY));
        assert_ne!(field(&second, CERTIFICATE_KEY), field(&first, CERTIFICATE_KEY));
        assert_eq!(plan(Some(&second), &names(), now()), Renew::Nothing);
        // The proxies still trust it: same CA.
        let tls = Arc::new(StreamTls::default());
        tls.set(material(&second).unwrap());
        handshake(&tls, &field(&first, CA_KEY).unwrap(), "windgap.windgap-system.svc").unwrap();
    }

    #[test]
    fn other_names_or_a_ca_near_its_end_mean_a_new_issue() {
        let first = renewed(None, "tls", &names(), now()).unwrap().unwrap();
        let moved = vec!["windgap.other.svc".to_string()];
        assert_eq!(plan(Some(&first), &moved, now()), Renew::Certificate);
        assert_eq!(plan(Some(&first), &names(), now() + CA_LIFETIME - CA_RENEW_BEFORE + 1), Renew::Everything);

        let mut broken = first.clone();
        broken.data.as_mut().unwrap().remove(PRIVATE_KEY_KEY);
        assert_eq!(plan(Some(&broken), &names(), now()), Renew::Certificate);
        broken.data.as_mut().unwrap().remove(CA_PRIVATE_KEY_KEY);
        assert_eq!(plan(Some(&broken), &names(), now()), Renew::Everything);
    }
}
