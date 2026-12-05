use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::stream::{drive, StreamClient, StreamEnd, StreamRun};

/// Printed once: why a DoT connection could not be opened.
static CONNECT_WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `--tls-insecure`: accept whatever certificate the target presents (a lab resolver with a
/// self-signed certificate). The handshake signatures are still checked.
#[derive(Debug)]
struct AcceptAnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAnyCertificate {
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
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn make_tls_connector(insecure: bool) -> anyhow::Result<TlsConnector> {
    // The provider is named: with more than one compiled in, rustls cannot pick a default.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .context("TLS protocol versions")?;
    let config = if insecure {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyCertificate(provider)))
            .with_no_client_auth()
    } else {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    Ok(TlsConnector::from(Arc::new(config)))
}

/// One DoT client: a persistent TLS connection, reopened when the target closes it.
pub async fn run_dot_worker(
    server_addr: SocketAddr,
    run: StreamRun,
    server_name: String,
    insecure: bool,
) {
    let connector = match make_tls_connector(insecure) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[dnsmark] DoT: cannot build the TLS client: {e:#}");
            return;
        }
    };
    let sni = match ServerName::try_from(server_name.as_str()).map(|n| n.to_owned()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[dnsmark] DoT: invalid server name '{server_name}': {e}");
            return;
        }
    };
    let mut client = StreamClient::new();
    while !run.shutdown.load(Ordering::Relaxed) {
        let connect = async {
            let tcp = TcpStream::connect(server_addr).await.context("TCP connect for DoT")?;
            let _ = tcp.set_nodelay(true);
            connector.connect(sni.clone(), tcp).await.context("TLS handshake")
        };
        let tls = match tokio::time::timeout(run.timeout, connect).await {
            Ok(Ok(s)) => s,
            failed => {
                let why = match failed {
                    Ok(Err(e)) => format!("{e:#}"),
                    _ => "timed out".to_string(),
                };
                if !CONNECT_WARNED.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "[dnsmark] warning: DoT connection to {server_addr} failed: {why}. Every \
                         failed connection counts as an error{}",
                        if insecure { "." } else { " (self-signed target: --tls-insecure)." });
                }
                run.stats.inc_error();
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        match drive(tls, &mut client, &run).await {
            StreamEnd::Shutdown => break,
            StreamEnd::Lost => {}
            // Do not hammer a target that turns the connection away.
            StreamEnd::Refused => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}
