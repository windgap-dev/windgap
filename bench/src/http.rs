//! The client the tests send their requests with.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::HOST;
use http_body_util::{BodyExt, Empty};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// Header in which the backend names the port a request came in on.
pub const PORT_HEADER: &str = "x-backend-port";

pub struct Reply {
    pub status: u16,
    headers: http::HeaderMap,
}

impl Reply {
    fn new(head: http::response::Parts) -> Self {
        Self { status: head.status.as_u16(), headers: head.headers }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)?.to_str().ok()
    }
}

/// Takes any certificate: the tests make their own, signed by nobody.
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
        verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Sends GET requests to a gateway's address under a host name. Connections
/// are kept and used again, as a client in front of a gateway does.
#[derive(Clone)]
pub struct Prober {
    client: Client<HttpConnector, Empty<Bytes>>,
    tls: TlsConnector,
}

impl Prober {
    pub fn new() -> Self {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        connector.set_connect_timeout(Some(Duration::from_secs(2)));
        #[allow(deprecated, reason = "the provider the proxies use")]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .expect("the provider has the default TLS versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
            .with_no_client_auth();
        Self {
            client: Client::builder(TokioExecutor::new()).pool_idle_timeout(Duration::from_secs(20)).build(connector),
            tls: TlsConnector::from(Arc::new(tls)),
        }
    }

    /// The reply, or in a word why there is none.
    pub async fn get(&self, address: &str, host: &str, path: &str, limit: Duration) -> Result<Reply, &'static str> {
        self.ask(address, host, path, &[], limit).await
    }

    /// The same with headers of the caller's.
    pub async fn ask(
        &self,
        address: &str,
        host: &str,
        path: &str,
        headers: &[(&str, &str)],
        limit: Duration,
    ) -> Result<Reply, &'static str> {
        let mut request = http::Request::get(format!("http://{address}{path}")).header(HOST, host);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Empty::new()).map_err(|_| "request")?;
        let exchange = async {
            let response = self
                .client
                .request(request)
                .await
                .map_err(|error| if error.is_connect() { "connect" } else { "broken" })?;
            let (head, body) = response.into_parts();
            body.collect().await.map_err(|_| "broken")?;
            Ok(Reply::new(head))
        };
        tokio::time::timeout(limit, exchange).await.unwrap_or(Err("timeout"))
    }

    /// The same over TLS on port 443, on a connection of its own, with the
    /// host name as the server name.
    pub async fn get_secure(
        &self,
        address: &str,
        host: &str,
        path: &str,
        limit: Duration,
    ) -> Result<Reply, &'static str> {
        let exchange = async {
            let socket = TcpStream::connect(format!("{address}:443")).await.map_err(|_| "connect")?;
            let _ = socket.set_nodelay(true);
            let name = ServerName::try_from(host.to_string()).map_err(|_| "request")?;
            let stream = self.tls.connect(name, socket).await.map_err(|_| "handshake")?;
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.map_err(|_| "broken")?;
            tokio::spawn(connection);
            let request = http::Request::get(path).header(HOST, host).body(Empty::<Bytes>::new());
            let response = sender.send_request(request.map_err(|_| "request")?).await.map_err(|_| "broken")?;
            let (head, body) = response.into_parts();
            body.collect().await.map_err(|_| "broken")?;
            Ok(Reply::new(head))
        };
        tokio::time::timeout(limit, exchange).await.unwrap_or(Err("timeout"))
    }

    /// Status of a request for `/`, or 0 without a reply.
    pub async fn status(&self, address: &str, host: &str) -> u16 {
        self.get(address, host, "/", Duration::from_secs(2)).await.map_or(0, |reply| reply.status)
    }

    /// Asks until the answer is 200. The time it took, or None at the limit.
    pub async fn until_ok(&self, address: &str, host: &str, limit: Duration) -> Option<Duration> {
        let started = Instant::now();
        while started.elapsed() < limit {
            if self.status(address, host).await == 200 {
                return Some(started.elapsed());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        None
    }
}
