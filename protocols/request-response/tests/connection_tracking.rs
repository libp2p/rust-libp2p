// Copyright 2026 LimeChain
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

//! Tests for how `Behaviour` tracks connections.
//!
//! `Behaviour` records a connection, and loads the requests queued for the peer into its handler,
//! in `handle_established_*_connection`. In a *composed* behaviour, a sibling may still deny the
//! connection after that. The swarm then reports a `DialFailure` or `ListenFailure` instead of
//! `ConnectionEstablished`, upon which the connection must be forgotten and its requests must fail.
//!
//! Otherwise, a phantom entry is left behind that no `ConnectionClosed` ever removes. Requests are
//! routed to it instead of dialing the peer, and closing the last real connection trips
//! `debug_assert_eq!(connections.is_empty(), remaining_established == 0)`.

use std::{
    io,
    task::{Context, Poll},
};

use futures::prelude::*;
use libp2p_core::{ConnectedPoint, Endpoint, Multiaddr, transport::PortUse};
use libp2p_identity::PeerId;
use libp2p_request_response as request_response;
use libp2p_request_response::{Codec, ProtocolSupport};
use libp2p_swarm::{
    ConnectionDenied, ConnectionId, DialError, ListenError, NetworkBehaviour, StreamProtocol,
    ToSwarm,
    behaviour::{ConnectionClosed, ConnectionEstablished, DialFailure, FromSwarm, ListenFailure},
};

#[derive(Clone, Default)]
struct DummyCodec;

impl Codec for DummyCodec {
    type Protocol = StreamProtocol;
    type Request = ();
    type Response = ();

    async fn read_request<T>(&mut self, _: &Self::Protocol, _: &mut T) -> io::Result<()>
    where
        T: AsyncRead + Unpin + Send,
    {
        Ok(())
    }
    async fn read_response<T>(&mut self, _: &Self::Protocol, _: &mut T) -> io::Result<()>
    where
        T: AsyncRead + Unpin + Send,
    {
        Ok(())
    }
    async fn write_request<T>(&mut self, _: &Self::Protocol, _: &mut T, _: ()) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        Ok(())
    }
    async fn write_response<T>(&mut self, _: &Self::Protocol, _: &mut T, _: ()) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        Ok(())
    }
}

fn behaviour() -> request_response::Behaviour<DummyCodec> {
    request_response::Behaviour::with_codec(
        DummyCodec,
        std::iter::once((StreamProtocol::new("/test/1"), ProtocolSupport::Full)),
        request_response::Config::default(),
    )
}

fn dialer_endpoint() -> ConnectedPoint {
    ConnectedPoint::Dialer {
        address: "/ip4/127.0.0.1/tcp/1".parse().unwrap(),
        role_override: Endpoint::Dialer,
        port_use: PortUse::Reuse,
    }
}

/// Reports `connection_id` as denied by a sibling behaviour, like the swarm does.
fn deny_inbound(
    behaviour: &mut request_response::Behaviour<DummyCodec>,
    connection_id: ConnectionId,
    peer: PeerId,
) {
    let addr = Multiaddr::empty();
    behaviour.on_swarm_event(FromSwarm::ListenFailure(ListenFailure {
        local_addr: &addr,
        send_back_addr: &addr,
        error: &ListenError::Denied {
            cause: ConnectionDenied::new(io::Error::other("denied")),
        },
        connection_id,
        peer_id: Some(peer),
    }));
}

/// Like [`deny_inbound`], but for a connection that we dialed.
fn deny_outbound(
    behaviour: &mut request_response::Behaviour<DummyCodec>,
    connection_id: ConnectionId,
    peer: PeerId,
) {
    behaviour.on_swarm_event(FromSwarm::DialFailure(DialFailure {
        peer_id: Some(peer),
        error: &DialError::Denied {
            cause: ConnectionDenied::new(io::Error::other("denied")),
        },
        connection_id,
    }));
}

/// Only the denied connection must be forgotten, not the real one to the same peer.
#[test]
fn denied_connection_leaves_no_phantom_on_last_close() {
    let mut behaviour = behaviour();
    let peer = PeerId::random();
    let addr: Multiaddr = "/ip4/127.0.0.1/tcp/10000".parse().unwrap();
    let endpoint = dialer_endpoint();

    let real = ConnectionId::new_unchecked(1);
    let phantom = ConnectionId::new_unchecked(2);

    behaviour
        .handle_established_inbound_connection(real, peer, &addr, &addr)
        .unwrap();
    behaviour.on_swarm_event(FromSwarm::ConnectionEstablished(ConnectionEstablished {
        peer_id: peer,
        connection_id: real,
        endpoint: &endpoint,
        failed_addresses: &[],
        other_established: 0,
    }));

    behaviour
        .handle_established_inbound_connection(phantom, peer, &addr, &addr)
        .unwrap();
    deny_inbound(&mut behaviour, phantom, peer);
    assert!(behaviour.is_connected(&peer));

    // Must not panic.
    behaviour.on_swarm_event(FromSwarm::ConnectionClosed(ConnectionClosed {
        peer_id: peer,
        connection_id: real,
        endpoint: &endpoint,
        cause: None,
        remaining_established: 0,
    }));
    assert!(!behaviour.is_connected(&peer));
}

/// The requests loaded into the handler of a denied connection are lost with it, so each of them
/// must be reported as failed. Later requests must dial the peer.
#[test]
fn denied_connection_fails_its_requests() {
    for deny in [deny_inbound, deny_outbound] {
        let mut behaviour = behaviour();
        let peer = PeerId::random();
        let addr = Multiaddr::empty();
        let connection_id = ConnectionId::new_unchecked(1);

        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);

        let request_id = behaviour.send_request(&peer, ());
        assert!(matches!(
            behaviour.poll(&mut cx),
            Poll::Ready(ToSwarm::Dial { .. })
        ));

        // Both directions load the queued request into the handler.
        behaviour
            .handle_established_inbound_connection(connection_id, peer, &addr, &addr)
            .unwrap();
        deny(&mut behaviour, connection_id, peer);

        assert!(!behaviour.is_connected(&peer));
        match behaviour.poll(&mut cx) {
            Poll::Ready(ToSwarm::GenerateEvent(request_response::Event::OutboundFailure {
                request_id: failed_request,
                ..
            })) => assert_eq!(failed_request, request_id),
            _ => panic!("expected the queued request to fail"),
        }
        assert!(behaviour.poll(&mut cx).is_pending());

        behaviour.send_request(&peer, ());
        assert!(matches!(
            behaviour.poll(&mut cx),
            Poll::Ready(ToSwarm::Dial { .. })
        ));
    }
}
