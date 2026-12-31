//! Certificates of the TLS listeners, chosen by server name in the handshake.
//!
//! Like the routing table, the store is replaced as a whole on every
//! snapshot, so a certificate changes without a restart.

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use anyhow::{Context, bail};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use pingora::listeners::TlsAccept;
use pingora::protocols::tls::TlsRef;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use windgap_core::{HostPattern, Snapshot, Tls};

#[derive(Default)]
pub struct CertStore {
    /// Gateway port to the certificates on it, most specific hostname first.
    ports: HashMap<u16, Vec<Entry>>,
}

struct Entry {
    host: HostPattern,
    source: Tls,
    key: Arc<CertifiedKey>,
}

impl CertStore {
    /// Loads the certificates of a snapshot. Those that did not change are
    /// taken from `previous`: parsing a key is not free. A certificate that
    /// does not load is left out, and its listener then refuses handshakes.
    pub fn build(snapshot: &Snapshot, previous: &CertStore) -> Self {
        let loaded: HashMap<&Tls, &Arc<CertifiedKey>> =
            previous.ports.values().flatten().map(|entry| (&entry.source, &entry.key)).collect();
        let mut ports: HashMap<u16, Vec<Entry>> = HashMap::new();
        for listener in &snapshot.listeners {
            let Some(tls) = &listener.tls else { continue };
            let key = match loaded.get(tls) {
                Some(key) => Arc::clone(key),
                None => match load(tls) {
                    Ok(key) => Arc::new(key),
                    Err(error) => {
                        let error = format!("{error:#}");
                        tracing::warn!(listener = listener.name, error, "certificate rejected");
                        continue;
                    }
                },
            };
            let host = listener.hostname.as_deref().map_or(HostPattern::Any, HostPattern::parse);
            ports.entry(listener.port).or_default().push(Entry { host, source: tls.clone(), key });
        }
        for entries in ports.values_mut() {
            entries.sort_by_key(|e| e.host.precedence());
        }
        Self { ports }
    }

    /// The certificate for a connection to a Gateway port.
    fn find(&self, port: u16, server_name: Option<&str>) -> Option<Arc<CertifiedKey>> {
        let entries = self.ports.get(&port)?;
        let entry = match server_name {
            Some(name) => {
                let name = name.to_ascii_lowercase();
                entries.iter().find(|e| e.host.matches(&name))
            }
            // A client that sends no name gets the listener that takes every
            // host, or else the first one.
            None => entries.iter().find(|e| e.host == HostPattern::Any).or(entries.first()),
        };
        entry.map(|e| e.key.clone())
    }

    pub fn len(&self) -> usize {
        self.ports.values().map(Vec::len).sum()
    }
}

fn load(tls: &Tls) -> anyhow::Result<CertifiedKey> {
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(tls.certificate.as_bytes())
        .collect::<Result<_, _>>()
        .context("reading the certificate chain")?;
    if chain.is_empty() {
        bail!("the certificate chain is empty");
    }
    let key = PrivateKeyDer::from_pem_slice(tls.private_key.as_bytes()).context("reading the private key")?;
    let provider = CryptoProvider::get_default().context("no TLS crypto provider is installed")?;
    CertifiedKey::from_der(chain, key, provider).context("pairing the certificate with its key")
}

/// Answers the handshakes of one TLS port from the current store.
pub struct Resolver {
    /// The Gateway port this resolver's listener serves.
    port: u16,
    certs: Arc<ArcSwap<CertStore>>,
}

impl Resolver {
    pub fn new(port: u16, certs: Arc<ArcSwap<CertStore>>) -> Self {
        Self { port, certs }
    }
}

impl fmt::Debug for Resolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Resolver").field("port", &self.port).finish_non_exhaustive()
    }
}

impl ResolvesServerCert for Resolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.certs.load().find(self.port, hello.server_name())
    }
}

/// The server name a client asked for in its handshake, in lowercase.
pub struct ServerName(pub String);

/// Keeps a connection's server name for its requests: the gateway reads it
/// to tell a request that came on a connection made for another listener.
pub struct KeepServerName;

#[async_trait]
impl TlsAccept for KeepServerName {
    async fn handshake_complete_callback(&self, tls: &TlsRef) -> Option<Arc<dyn Any + Send + Sync>> {
        let name = tls.server_name()?;
        Some(Arc::new(ServerName(name.to_ascii_lowercase())))
    }
}

#[cfg(test)]
mod tests {
    use windgap_core::Listener;

    use super::*;

    fn listener(name: &str, hostname: Option<&str>, tls: Tls) -> Listener {
        Listener {
            name: name.into(),
            port: 443,
            hostname: hostname.map(str::to_string),
            tls: Some(tls),
            routes: vec![],
        }
    }

    fn certificate(hostname: &str) -> Tls {
        let made = rcgen::generate_simple_self_signed(vec![hostname.to_string()]).expect("test certificate");
        Tls { certificate: made.cert.pem().into(), private_key: made.signing_key.serialize_pem().into() }
    }

    #[test]
    fn the_most_specific_listener_answers_a_server_name() {
        pingora::tls::install_default_crypto_provider();
        let (any, exact, wild) = (certificate("any"), certificate("a.example.com"), certificate("*.example.com"));
        let snapshot = Snapshot {
            version: "1".into(),
            listeners: vec![
                listener("any", None, any),
                listener("wild", Some("*.example.com"), wild),
                listener("exact", Some("a.example.com"), exact),
                listener("broken", Some("broken.test"), Tls { certificate: "no".into(), private_key: "no".into() }),
            ],
        };
        let store = CertStore::build(&snapshot, &CertStore::default());
        assert_eq!(store.len(), 3);

        let serves = |name: Option<&str>, listener: usize| {
            let found = store.find(443, name).expect("a certificate");
            let wanted =
                &store.ports[&443].iter().find(|e| Some(&e.source) == snapshot.listeners[listener].tls.as_ref());
            Arc::ptr_eq(&found, &wanted.unwrap().key)
        };
        assert!(serves(Some("A.Example.com"), 2));
        assert!(serves(Some("b.example.com"), 1));
        assert!(serves(Some("other.test"), 0));
        assert!(serves(None, 0));
        assert!(store.find(8443, Some("a.example.com")).is_none());

        // An unchanged certificate keeps its parsed key.
        let again = CertStore::build(&snapshot, &store);
        assert!(Arc::ptr_eq(&again.find(443, None).unwrap(), &store.find(443, None).unwrap()));
    }
}
