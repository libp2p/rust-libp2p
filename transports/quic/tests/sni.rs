#![cfg(feature = "tokio")]

use std::sync::{Arc, Mutex};

use libp2p_core::{
    Endpoint, Transport,
    transport::{DialOpts, PortUse},
};
use libp2p_quic as quic;
use quinn::rustls;

#[derive(Debug, Default)]
struct Seen(Mutex<Vec<Option<String>>>);

impl rustls::server::ResolvesServerCert for Seen {
    fn resolve(
        &self,
        hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        self.0
            .lock()
            .unwrap()
            .push(hello.server_name().map(str::to_owned));
        None
    }
}

#[tokio::test]
async fn dial_sends_no_server_name() {
    let seen = Arc::new(Seen::default());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(seen.clone());
    tls.alpn_protocols = vec![b"libp2p".to_vec()];
    let tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
    let config = quinn::ServerConfig::with_crypto(Arc::new(tls));
    let server = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let port = server.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Some(c) = server.accept().await {
            let _ = c.await;
        }
    });

    let key = libp2p_identity::Keypair::generate_ed25519();
    let mut transport = quic::tokio::Transport::new(quic::Config::new(&key));
    let addr = format!("/ip4/127.0.0.1/udp/{port}/quic-v1")
        .parse()
        .unwrap();
    let opts = DialOpts {
        role: Endpoint::Dialer,
        port_use: PortUse::New,
    };
    let _ = transport.dial(addr, opts).unwrap().await;

    assert_eq!(*seen.0.lock().unwrap(), vec![None]);
}
