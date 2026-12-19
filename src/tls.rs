//! TLS for `axum::serve`, with rustls.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::serve::Listener;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::{rustls, server::TlsStream, TlsAcceptor};

use crate::config::TlsConfig;

const HANDSHAKE: Duration = Duration::from_secs(10);

pub struct TlsListener {
    address: SocketAddr,
    ready: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
}

impl TlsListener {
    pub fn new(tcp: TcpListener, config: &TlsConfig) -> Result<Self> {
        let acceptor = acceptor(config)?;
        let address = tcp.local_addr()?;
        let (send, ready) = mpsc::channel(64);
        tokio::spawn(accept(tcp, acceptor, send));
        Ok(Self { address, ready })
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.ready.recv().await {
            Some(connection) => connection,
            // The accepting task never ends while this is here to receive.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.address)
    }
}

/// Each handshake in its own task: a client that is slow at it holds up nobody.
async fn accept(tcp: TcpListener, acceptor: TlsAcceptor, send: mpsc::Sender<(TlsStream<TcpStream>, SocketAddr)>) {
    loop {
        let (stream, peer) = tokio::select! {
            accepted = tcp.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    tracing::warn!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            () = send.closed() => return,
        };
        let (acceptor, send) = (acceptor.clone(), send.clone());
        tokio::spawn(async move {
            match tokio::time::timeout(HANDSHAKE, acceptor.accept(stream)).await {
                Ok(Ok(stream)) => {
                    let _ = send.send((stream, peer)).await;
                }
                Ok(Err(e)) => tracing::debug!("TLS handshake with {peer}: {e}"),
                Err(_) => tracing::debug!("TLS handshake with {peer}: timed out"),
            }
        });
    }
}

fn acceptor(config: &TlsConfig) -> Result<TlsAcceptor> {
    let cert = std::fs::read(&config.cert).with_context(|| format!("TLS certificate {}", config.cert))?;
    let key = std::fs::read(&config.key).with_context(|| format!("TLS key {}", config.key))?;
    let certs = rustls_pemfile::certs(&mut cert.as_slice())
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("TLS certificate {}", config.cert))?;
    anyhow::ensure!(!certs.is_empty(), "no certificate in {}", config.cert);
    let key = rustls_pemfile::private_key(&mut key.as_slice())
        .with_context(|| format!("TLS key {}", config.key))?
        .with_context(|| format!("no private key in {}", config.key))?;
    let mut server = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("the TLS certificate and key")?;
    server.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(server)))
}
