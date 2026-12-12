//! TLS and plain HTTP on one port (7091).
//!
//! A Gen-2 Miniserver reaches the audioserver over TLS on 7091 when it relays a remote App
//! or Web UI session (`wss://{miniserver}/proxy/{uuid}/`), while LAN clients speak plain
//! `ws://` to the same port. Each connection is sorted by its first byte: `0x16` (a TLS
//! handshake record) is TLS, anything else (an HTTP verb) is plain. The Miniserver does not
//! check the certificate's issuer, so a self-signed one made at startup is enough; the same
//! approach as the reference emulator's
//! [protocolDispatcher](https://github.com/lox-audioserver/lox-audioserver/blob/dev/src/adapters/loxone/http/protocolDispatcher.ts).
//! See [docs/traffic-paths.md](../docs/traffic-paths.md#how-the-app-reaches-7091-app--web-ui-17x).

use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use anyhow::Context as _;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::timeout,
};
use tokio_rustls::{server::TlsStream, TlsAcceptor};
use tracing::{debug, warn};

/// First byte of a TLS record carrying a handshake (the ClientHello).
const TLS_HANDSHAKE: u8 = 0x16;
/// A client that sends nothing for this long is dropped (HTTP and TLS clients speak first).
const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections sorted but not yet taken by the server.
const BACKLOG: usize = 64;

/// A TLS acceptor with a fresh self-signed certificate for `names` (HTTP/1.1 only, so a
/// WebSocket upgrade works over it).
pub fn self_signed_acceptor(names: Vec<String>) -> anyhow::Result<TlsAcceptor> {
    let certified =
        rcgen::generate_simple_self_signed(names).context("generate self-signed certificate")?;
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        certified.signing_key.serialize_der(),
    ));
    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key)
        .context("tls server config")?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// A connection as the client opened it: plain TCP or TLS over TCP.
pub enum MaybeTls {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for MaybeTls {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            MaybeTls::Plain(s) => Pin::new(s).poll_read(cx, buf),
            MaybeTls::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MaybeTls {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            MaybeTls::Plain(s) => Pin::new(s).poll_write(cx, buf),
            MaybeTls::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            MaybeTls::Plain(s) => Pin::new(s).poll_write_vectored(cx, bufs),
            MaybeTls::Tls(s) => Pin::new(s.as_mut()).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            MaybeTls::Plain(s) => s.is_write_vectored(),
            MaybeTls::Tls(s) => s.is_write_vectored(),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            MaybeTls::Plain(s) => Pin::new(s).poll_flush(cx),
            MaybeTls::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            MaybeTls::Plain(s) => Pin::new(s).poll_shutdown(cx),
            MaybeTls::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// An [`axum::serve::Listener`] that answers TLS and plain HTTP on one port. Each connection
/// is sorted (and its handshake done) in its own task, so a slow client holds up no other.
pub struct DualListener {
    ready: mpsc::Receiver<(MaybeTls, SocketAddr)>,
    local: SocketAddr,
}

impl DualListener {
    pub fn new(listener: TcpListener, acceptor: TlsAcceptor) -> io::Result<Self> {
        let local = listener.local_addr()?;
        let (tx, ready) = mpsc::channel(BACKLOG);
        tokio::spawn(accept_loop(listener, acceptor, tx, local.port()));
        Ok(Self { ready, local })
    }
}

impl axum::serve::Listener for DualListener {
    type Io = MaybeTls;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.ready.recv().await {
            Some(conn) => conn,
            // The accept loop only ends when the server is gone.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local)
    }
}

async fn accept_loop(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    tx: mpsc::Sender<(MaybeTls, SocketAddr)>,
    port: u16,
) {
    while !tx.is_closed() {
        let (stream, peer) = match listener.accept().await {
            Ok(conn) => conn,
            Err(e) => {
                // Out of file descriptors and the like: wait instead of spinning.
                warn!(port, error = %e, "accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let tx = tx.clone();
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            if let Some(io) = sort_connection(stream, &acceptor, port, peer).await {
                let _ = tx.send((io, peer)).await;
            }
        });
    }
}

/// Waits for the client's first byte and returns the connection as plain or (after the
/// handshake) TLS; `None` when it closes, stays silent or fails the handshake.
async fn sort_connection(
    stream: TcpStream,
    acceptor: &TlsAcceptor,
    port: u16,
    peer: SocketAddr,
) -> Option<MaybeTls> {
    let mut first = [0u8; 1];
    match timeout(FIRST_BYTE_TIMEOUT, stream.peek(&mut first)).await {
        Ok(Ok(1)) => {}
        _ => {
            debug!(port, %peer, "connection closed or silent before its first byte");
            return None;
        }
    }
    if first[0] != TLS_HANDSHAKE {
        return Some(MaybeTls::Plain(stream));
    }
    match timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
        Ok(Ok(tls)) => {
            debug!(port, %peer, "tls connection accepted");
            Some(MaybeTls::Tls(Box::new(tls)))
        }
        // The App's try of `wss://…dyndns.loxonecloud.com:7091` checks for Loxone's own
        // certificate and then falls back to plain `ws://`: expected, so only at debug.
        Ok(Err(e)) if client_refused_certificate(&e) => {
            debug!(port, %peer, error = %e, "tls handshake refused our certificate");
            None
        }
        Ok(Err(e)) => {
            warn!(port, %peer, error = %e, "tls handshake failed");
            None
        }
        Err(_) => {
            warn!(port, %peer, "tls handshake timed out");
            None
        }
    }
}

/// Whether the client ended the handshake because it does not trust our certificate.
fn client_refused_certificate(error: &io::Error) -> bool {
    use rustls::AlertDescription::{BadCertificate, CertificateUnknown, UnknownCA};
    matches!(
        error
            .get_ref()
            .and_then(|e| e.downcast_ref::<rustls::Error>()),
        Some(rustls::Error::AlertReceived(
            CertificateUnknown | BadCertificate | UnknownCA
        ))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};
    use rustls::{
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        pki_types::{CertificateDer, ServerName, UnixTime},
        DigitallySignedStruct, SignatureScheme,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::TlsConnector;

    /// Accepts any certificate, as the Miniserver does.
    #[derive(Debug)]
    struct AnyCert;

    impl ServerCertVerifier for AnyCert {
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
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            rustls::crypto::aws_lc_rs::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    async fn serve() -> SocketAddr {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let acceptor = self_signed_acceptor(vec!["audioserver".into()]).unwrap();
        let listener = DualListener::new(tcp, acceptor).unwrap();
        let addr = listener.local;
        let app = Router::new().route("/", get(|| async { "hello" }));
        tokio::spawn(async move { axum::serve(listener, app).await });
        addr
    }

    async fn get_root<S: AsyncRead + AsyncWrite + Unpin>(mut s: S) -> String {
        s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn plain_and_tls_share_the_port() {
        let addr = serve().await;

        let plain = get_root(TcpStream::connect(addr).await.unwrap()).await;
        assert!(plain.starts_with("HTTP/1.1 200"), "{plain}");
        assert!(plain.ends_with("hello"));

        for versions in [&rustls::version::TLS12, &rustls::version::TLS13] {
            let config = rustls::ClientConfig::builder_with_protocol_versions(&[versions])
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AnyCert))
                .with_no_client_auth();
            let tls = TlsConnector::from(Arc::new(config))
                .connect(
                    ServerName::try_from("audioserver").unwrap(),
                    TcpStream::connect(addr).await.unwrap(),
                )
                .await
                .unwrap();
            let secure = get_root(tls).await;
            assert!(secure.starts_with("HTTP/1.1 200"), "{secure}");
            assert!(secure.ends_with("hello"));
        }
    }

    #[test]
    fn only_a_refused_certificate_counts_as_refused() {
        use rustls::AlertDescription;
        let alert = |a| io::Error::new(io::ErrorKind::InvalidData, rustls::Error::AlertReceived(a));
        assert!(client_refused_certificate(&alert(
            AlertDescription::CertificateUnknown
        )));
        assert!(client_refused_certificate(&alert(
            AlertDescription::UnknownCA
        )));
        assert!(client_refused_certificate(&alert(
            AlertDescription::BadCertificate
        )));
        assert!(!client_refused_certificate(&alert(
            AlertDescription::HandshakeFailure
        )));
        assert!(!client_refused_certificate(&io::Error::new(
            io::ErrorKind::InvalidData,
            rustls::Error::General("x".into())
        )));
        assert!(!client_refused_certificate(&io::Error::from(
            io::ErrorKind::ConnectionReset
        )));
    }

    /// A client that checks certificates (the App's cloud-name try) is told so by rustls the
    /// way [`client_refused_certificate`] recognises.
    #[tokio::test]
    async fn a_checking_client_refuses_the_self_signed_certificate() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let acceptor = self_signed_acceptor(vec!["audioserver".into()]).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = tcp.accept().await.unwrap();
            acceptor.accept(stream).await.err()
        });
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let _ = TlsConnector::from(Arc::new(config))
            .connect(
                ServerName::try_from("audioserver").unwrap(),
                TcpStream::connect(addr).await.unwrap(),
            )
            .await;
        let error = server.await.unwrap().expect("handshake fails");
        assert!(client_refused_certificate(&error), "{error}");
    }

    #[tokio::test]
    async fn a_failed_handshake_does_not_stop_the_listener() {
        let addr = serve().await;

        // A TLS record type byte followed by garbage.
        let mut bad = TcpStream::connect(addr).await.unwrap();
        bad.write_all(&[TLS_HANDSHAKE, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        let mut sink = Vec::new();
        let _ = bad.read_to_end(&mut sink).await;

        let plain = get_root(TcpStream::connect(addr).await.unwrap()).await;
        assert!(plain.starts_with("HTTP/1.1 200"), "{plain}");
    }
}
