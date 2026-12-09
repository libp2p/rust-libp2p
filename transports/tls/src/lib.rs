// Copyright 2021 Parity Technologies (UK) Ltd.
// Copyright 2022 Protocol Labs.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

//! TLS configuration based on libp2p TLS specs.
//!
//! See <https://github.com/libp2p/specs/blob/master/tls/tls.md>.

#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod certificate;
mod upgrade;
mod verifier;

use std::sync::Arc;

use certificate::AlwaysResolvesCert;
pub use futures_rustls::TlsStream;
use libp2p_identity::{Keypair, PeerId};
pub use upgrade::{Config, UpgradeError};

const P2P_ALPN: [u8; 6] = *b"libp2p";

/// The TLS key exchange groups a configuration offers and accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum KeyExchange {
    /// Offer the hybrid X25519MLKEM768 group first and accept the classical groups as well.
    ///
    /// A peer without X25519MLKEM768 still connects, over a classical group.
    #[default]
    PreferPostQuantum,
    /// Offer and accept X25519MLKEM768 only.
    ///
    /// The handshake fails with a peer that does not support X25519MLKEM768.
    /// Use this when a classical fallback is not acceptable.
    RequirePostQuantum,
}

/// The AWS-LC provider with libp2p's cipher suites and the groups `key_exchange` allows.
fn crypto_provider(key_exchange: KeyExchange) -> rustls::crypto::CryptoProvider {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.cipher_suites = verifier::CIPHERSUITES.to_vec();
    match key_exchange {
        KeyExchange::PreferPostQuantum => {}
        KeyExchange::RequirePostQuantum => {
            provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
        }
    }
    provider
}

/// Create a TLS client configuration for libp2p.
pub fn make_client_config(
    keypair: &Keypair,
    remote_peer_id: Option<PeerId>,
) -> Result<rustls::ClientConfig, certificate::GenError> {
    make_client_config_with_key_exchange(keypair, remote_peer_id, KeyExchange::default())
}

/// Create a TLS client configuration for libp2p that offers the groups `key_exchange` allows.
pub fn make_client_config_with_key_exchange(
    keypair: &Keypair,
    remote_peer_id: Option<PeerId>,
    key_exchange: KeyExchange,
) -> Result<rustls::ClientConfig, certificate::GenError> {
    client_config(keypair, remote_peer_id, crypto_provider(key_exchange))
}

fn client_config(
    keypair: &Keypair,
    remote_peer_id: Option<PeerId>,
    provider: rustls::crypto::CryptoProvider,
) -> Result<rustls::ClientConfig, certificate::GenError> {
    let (certificate, private_key) = certificate::generate(keypair)?;

    let cert_resolver = Arc::new(
        AlwaysResolvesCert::new(certificate, &private_key)
            .expect("Client cert key DER is valid; qed"),
    );

    let mut crypto = rustls::ClientConfig::builder_with_provider(provider.into())
        .with_protocol_versions(verifier::PROTOCOL_VERSIONS)
        .expect("Cipher suites and kx groups are configured; qed")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(
            verifier::Libp2pCertificateVerifier::with_remote_peer_id(remote_peer_id),
        ))
        .with_client_cert_resolver(cert_resolver);
    crypto.alpn_protocols = vec![P2P_ALPN.to_vec()];
    crypto.key_log = Arc::new(rustls::KeyLogFile::new());

    Ok(crypto)
}

/// Create a TLS server configuration for libp2p.
pub fn make_server_config(
    keypair: &Keypair,
) -> Result<rustls::ServerConfig, certificate::GenError> {
    make_server_config_with_key_exchange(keypair, KeyExchange::default())
}

/// Create a TLS server configuration for libp2p that accepts the groups `key_exchange` allows.
pub fn make_server_config_with_key_exchange(
    keypair: &Keypair,
    key_exchange: KeyExchange,
) -> Result<rustls::ServerConfig, certificate::GenError> {
    server_config(keypair, crypto_provider(key_exchange))
}

fn server_config(
    keypair: &Keypair,
    provider: rustls::crypto::CryptoProvider,
) -> Result<rustls::ServerConfig, certificate::GenError> {
    let (certificate, private_key) = certificate::generate(keypair)?;

    let cert_resolver = Arc::new(
        AlwaysResolvesCert::new(certificate, &private_key)
            .expect("Server cert key DER is valid; qed"),
    );

    let mut crypto = rustls::ServerConfig::builder_with_provider(provider.into())
        .with_protocol_versions(verifier::PROTOCOL_VERSIONS)
        .expect("Cipher suites and kx groups are configured; qed")
        .with_client_cert_verifier(Arc::new(verifier::Libp2pCertificateVerifier::new()))
        .with_cert_resolver(cert_resolver);
    crypto.alpn_protocols = vec![P2P_ALPN.to_vec()];
    crypto.key_log = Arc::new(rustls::KeyLogFile::new());

    Ok(crypto)
}

#[cfg(test)]
mod tests {
    use rustls::{
        ClientConnection, NamedGroup, ServerConnection,
        crypto::{CryptoProvider, aws_lc_rs::kx_group},
        pki_types::ServerName,
    };

    use super::*;

    fn group_names(provider: &CryptoProvider) -> Vec<NamedGroup> {
        provider.kx_groups.iter().map(|g| g.name()).collect()
    }

    /// A provider that offers the classical X25519 group only, as a peer without
    /// post-quantum support would.
    fn classical_provider() -> CryptoProvider {
        let mut provider = crypto_provider(KeyExchange::PreferPostQuantum);
        provider.kx_groups = vec![kx_group::X25519];
        provider
    }

    /// Runs a TLS handshake in memory and returns the group the server negotiated.
    fn handshake(
        client: rustls::ClientConfig,
        server: rustls::ServerConfig,
    ) -> Result<NamedGroup, rustls::Error> {
        let name = ServerName::try_from("libp2p.invalid").unwrap();
        let mut client = ClientConnection::new(Arc::new(client), name)?;
        let mut server = ServerConnection::new(Arc::new(server))?;
        while client.is_handshaking() || server.is_handshaking() {
            let mut buf = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut buf).unwrap();
            }
            let mut rd = buf.as_slice();
            while !rd.is_empty() {
                server.read_tls(&mut rd).unwrap();
                server.process_new_packets()?;
            }
            let mut buf = Vec::new();
            while server.wants_write() {
                server.write_tls(&mut buf).unwrap();
            }
            let mut rd = buf.as_slice();
            while !rd.is_empty() {
                client.read_tls(&mut rd).unwrap();
                client.process_new_packets()?;
            }
        }
        Ok(server
            .negotiated_key_exchange_group()
            .expect("a finished handshake has a group")
            .name())
    }

    #[test]
    fn prefers_x25519_mlkem768() {
        let keypair = Keypair::generate_ed25519();
        let config = make_client_config(&keypair, None).unwrap();

        assert_eq!(
            config.crypto_provider().kx_groups[0].name(),
            NamedGroup::X25519MLKEM768
        );
    }

    #[test]
    fn default_still_offers_classical_groups() {
        let keypair = Keypair::generate_ed25519();
        let client = make_client_config(&keypair, None).unwrap();
        let server = make_server_config(&keypair).unwrap();

        assert!(group_names(client.crypto_provider()).contains(&NamedGroup::X25519));
        assert!(group_names(server.crypto_provider()).contains(&NamedGroup::X25519));
    }

    #[test]
    fn require_post_quantum_offers_only_x25519_mlkem768() {
        let keypair = Keypair::generate_ed25519();
        let strict = KeyExchange::RequirePostQuantum;
        let client = make_client_config_with_key_exchange(&keypair, None, strict).unwrap();
        let server = make_server_config_with_key_exchange(&keypair, strict).unwrap();

        assert_eq!(
            group_names(client.crypto_provider()),
            [NamedGroup::X25519MLKEM768]
        );
        assert_eq!(
            group_names(server.crypto_provider()),
            [NamedGroup::X25519MLKEM768]
        );
    }

    #[test]
    fn strict_peers_negotiate_x25519_mlkem768() {
        let (a, b) = (Keypair::generate_ed25519(), Keypair::generate_ed25519());
        let strict = KeyExchange::RequirePostQuantum;
        let client = make_client_config_with_key_exchange(&a, None, strict).unwrap();
        let server = make_server_config_with_key_exchange(&b, strict).unwrap();

        assert_eq!(
            handshake(client, server).unwrap(),
            NamedGroup::X25519MLKEM768
        );
    }

    #[test]
    fn strict_server_accepts_default_client() {
        let (a, b) = (Keypair::generate_ed25519(), Keypair::generate_ed25519());
        let client = make_client_config(&a, None).unwrap();
        let server =
            make_server_config_with_key_exchange(&b, KeyExchange::RequirePostQuantum).unwrap();

        assert_eq!(
            handshake(client, server).unwrap(),
            NamedGroup::X25519MLKEM768
        );
    }

    /// The client supports X25519MLKEM768 but sends an X25519 key share first, so the
    /// strict server has to ask for the hybrid group with a HelloRetryRequest.
    #[test]
    fn strict_server_accepts_client_that_orders_x25519_first() {
        let (a, b) = (Keypair::generate_ed25519(), Keypair::generate_ed25519());
        let mut provider = crypto_provider(KeyExchange::PreferPostQuantum);
        provider.kx_groups = vec![kx_group::X25519, kx_group::X25519MLKEM768];
        let client = client_config(&a, None, provider).unwrap();
        let server =
            make_server_config_with_key_exchange(&b, KeyExchange::RequirePostQuantum).unwrap();

        assert_eq!(
            handshake(client, server).unwrap(),
            NamedGroup::X25519MLKEM768
        );
    }

    #[test]
    fn default_server_accepts_classical_client() {
        let (a, b) = (Keypair::generate_ed25519(), Keypair::generate_ed25519());
        let client = client_config(&a, None, classical_provider()).unwrap();
        let server = make_server_config(&b).unwrap();

        assert_eq!(handshake(client, server).unwrap(), NamedGroup::X25519);
    }

    #[test]
    fn strict_server_refuses_classical_client() {
        let (a, b) = (Keypair::generate_ed25519(), Keypair::generate_ed25519());
        let client = client_config(&a, None, classical_provider()).unwrap();
        let server =
            make_server_config_with_key_exchange(&b, KeyExchange::RequirePostQuantum).unwrap();

        assert!(handshake(client, server).is_err());
    }

    #[test]
    fn strict_client_refuses_classical_server() {
        let (a, b) = (Keypair::generate_ed25519(), Keypair::generate_ed25519());
        let client =
            make_client_config_with_key_exchange(&a, None, KeyExchange::RequirePostQuantum)
                .unwrap();
        let server = server_config(&b, classical_provider()).unwrap();

        assert!(handshake(client, server).is_err());
    }
}
