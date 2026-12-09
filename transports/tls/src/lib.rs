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

/// The AWS-LC crypto provider with libp2p's cipher suites.
///
/// If `require_post_quantum` is set, the only key exchange group is
/// X25519MLKEM768, so handshakes fail with peers that do not support it.
fn crypto_provider(require_post_quantum: bool) -> rustls::crypto::CryptoProvider {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.cipher_suites = verifier::CIPHERSUITES.to_vec();
    if require_post_quantum {
        provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
    }
    provider
}

/// Create a TLS client configuration for libp2p.
///
/// Only offers the X25519MLKEM768 key exchange group if `require_post_quantum`
/// is set; otherwise X25519MLKEM768 is preferred but classical groups remain
/// available.
pub fn make_client_config(
    keypair: &Keypair,
    remote_peer_id: Option<PeerId>,
    require_post_quantum: bool,
) -> Result<rustls::ClientConfig, certificate::GenError> {
    client_config(
        keypair,
        remote_peer_id,
        crypto_provider(require_post_quantum),
    )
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
///
/// Only accepts the X25519MLKEM768 key exchange group if `require_post_quantum`
/// is set; otherwise X25519MLKEM768 is preferred but classical groups remain
/// available.
pub fn make_server_config(
    keypair: &Keypair,
    require_post_quantum: bool,
) -> Result<rustls::ServerConfig, certificate::GenError> {
    server_config(keypair, crypto_provider(require_post_quantum))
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

    /// A provider with libp2p's cipher suites offering exactly `groups`.
    fn provider_with_groups(
        groups: &[&'static dyn rustls::crypto::SupportedKxGroup],
    ) -> CryptoProvider {
        let mut provider = crypto_provider(false);
        provider.kx_groups = groups.to_vec();
        provider
    }

    /// Runs a TLS handshake in memory and returns the negotiated group.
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

    fn group_names(provider: &CryptoProvider) -> Vec<NamedGroup> {
        provider.kx_groups.iter().map(|g| g.name()).collect()
    }

    #[test]
    fn require_post_quantum_restricts_the_key_exchange_groups() {
        let keypair = Keypair::generate_ed25519();

        let default_client = make_client_config(&keypair, None, false).unwrap();
        let default_server = make_server_config(&keypair, false).unwrap();
        for provider in [
            default_client.crypto_provider(),
            default_server.crypto_provider(),
        ] {
            let groups = group_names(provider);
            assert_eq!(groups[0], NamedGroup::X25519MLKEM768);
            assert!(groups.contains(&NamedGroup::X25519));
        }

        let strict_client = make_client_config(&keypair, None, true).unwrap();
        let strict_server = make_server_config(&keypair, true).unwrap();
        for provider in [
            strict_client.crypto_provider(),
            strict_server.crypto_provider(),
        ] {
            assert_eq!(group_names(provider), [NamedGroup::X25519MLKEM768]);
        }
    }

    #[test]
    fn handshakes_succeed_when_the_peers_share_a_post_quantum_group() {
        let (a, b) = (Keypair::generate_ed25519(), Keypair::generate_ed25519());

        // Every combination of default and strict on both sides negotiates
        // the hybrid group.
        for client_strict in [false, true] {
            for server_strict in [false, true] {
                let client = make_client_config(&a, None, client_strict).unwrap();
                let server = make_server_config(&b, server_strict).unwrap();
                assert_eq!(
                    handshake(client, server).unwrap(),
                    NamedGroup::X25519MLKEM768,
                    "client_strict={client_strict}, server_strict={server_strict}"
                );
            }
        }

        // A client that supports the hybrid group but sends an X25519 share
        // first makes the strict server ask for it with a HelloRetryRequest.
        let client = client_config(
            &a,
            None,
            provider_with_groups(&[kx_group::X25519, kx_group::X25519MLKEM768]),
        )
        .unwrap();
        let server = make_server_config(&b, true).unwrap();
        assert_eq!(
            handshake(client, server).unwrap(),
            NamedGroup::X25519MLKEM768
        );

        // The default server still accepts a peer without post-quantum
        // support, over a classical group.
        let client = client_config(&a, None, provider_with_groups(&[kx_group::X25519])).unwrap();
        let server = make_server_config(&b, false).unwrap();
        assert_eq!(handshake(client, server).unwrap(), NamedGroup::X25519);
    }

    #[test]
    fn handshakes_fail_without_a_shared_post_quantum_group() {
        let (a, b) = (Keypair::generate_ed25519(), Keypair::generate_ed25519());
        let classical_client =
            || client_config(&a, None, provider_with_groups(&[kx_group::X25519])).unwrap();

        let strict_server = make_server_config(&b, true).unwrap();
        assert!(handshake(classical_client(), strict_server).is_err());

        let strict_client = make_client_config(&a, None, true).unwrap();
        let classical_server =
            server_config(&b, provider_with_groups(&[kx_group::X25519])).unwrap();
        assert!(handshake(strict_client, classical_server).is_err());
    }
}
