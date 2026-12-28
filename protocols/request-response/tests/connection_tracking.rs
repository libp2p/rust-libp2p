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
    ConnectionDenied, ConnectionId, ListenError, NetworkBehaviour, StreamProtocol, ToSwarm,
    behaviour::{ConnectionClosed, ConnectionEstablished, FromSwarm, ListenFailure},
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
fn denied_inbound_connection_fails_its_requests() {
    let mut behaviour = behaviour();
    let peer = PeerId::random();
    let addr = Multiaddr::empty();
    let connection_id = ConnectionId::new_unchecked(1);

    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);

    // We are dialing the peer for our request when it connects to us.
    let request_id = behaviour.send_request(&peer, ());
    assert!(matches!(
        behaviour.poll(&mut cx),
        Poll::Ready(ToSwarm::Dial { .. })
    ));
    drop(
        behaviour
            .handle_established_inbound_connection(connection_id, peer, &addr, &addr)
            .unwrap(),
    );
    deny_inbound(&mut behaviour, connection_id, peer);

    assert!(!behaviour.is_connected(&peer));
    assert!(!behaviour.is_pending_outbound(&peer, &request_id));
    match behaviour.poll(&mut cx) {
        Poll::Ready(ToSwarm::GenerateEvent(request_response::Event::OutboundFailure {
            request_id: failed_request,
            error: request_response::OutboundFailure::ConnectionClosed,
            ..
        })) => assert_eq!(failed_request, request_id),
        _ => panic!("expected OutboundFailure::ConnectionClosed for the queued request"),
    }
    assert!(behaviour.poll(&mut cx).is_pending());

    behaviour.send_request(&peer, ());
    assert!(matches!(
        behaviour.poll(&mut cx),
        Poll::Ready(ToSwarm::Dial { .. })
    ));
}

/// Tests against a real swarm, whose behaviour has a sibling that denies the first connection.
// The `cbor` feature enables the derive macro of `libp2p-swarm`.
#[cfg(feature = "cbor")]
mod composed {
    use std::convert::Infallible;

    use libp2p_request_response::{Event, Message, OutboundFailure};
    use libp2p_swarm::{Swarm, SwarmEvent, THandler, THandlerInEvent, THandlerOutEvent, dummy};
    use libp2p_swarm_test::SwarmExt;

    use super::*;

    #[derive(NetworkBehaviour)]
    #[behaviour(prelude = "libp2p_swarm::derive_prelude")]
    struct Composed {
        // The order matters: connections are denied after `request_response` has seen them.
        request_response: request_response::Behaviour<DummyCodec>,
        deny_first: DenyFirst,
    }

    impl Composed {
        fn new() -> Self {
            Self {
                request_response: behaviour(),
                deny_first: DenyFirst { denied: false },
            }
        }
    }

    struct DenyFirst {
        denied: bool,
    }

    impl DenyFirst {
        fn handler(&mut self) -> Result<dummy::ConnectionHandler, ConnectionDenied> {
            if !std::mem::replace(&mut self.denied, true) {
                return Err(ConnectionDenied::new(io::Error::other("denied")));
            }
            Ok(dummy::ConnectionHandler)
        }
    }

    impl NetworkBehaviour for DenyFirst {
        type ConnectionHandler = dummy::ConnectionHandler;
        type ToSwarm = Infallible;

        fn handle_established_inbound_connection(
            &mut self,
            _: ConnectionId,
            _: PeerId,
            _: &Multiaddr,
            _: &Multiaddr,
        ) -> Result<THandler<Self>, ConnectionDenied> {
            self.handler()
        }

        fn handle_established_outbound_connection(
            &mut self,
            _: ConnectionId,
            _: PeerId,
            _: &Multiaddr,
            _: Endpoint,
            _: PortUse,
        ) -> Result<THandler<Self>, ConnectionDenied> {
            self.handler()
        }

        fn on_swarm_event(&mut self, _: FromSwarm) {}

        fn on_connection_handler_event(
            &mut self,
            _: PeerId,
            _: ConnectionId,
            event: THandlerOutEvent<Self>,
        ) {
            match event {}
        }

        fn poll(
            &mut self,
            _: &mut Context<'_>,
        ) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn denied_outbound_connection() {
        let mut listener = Swarm::new_ephemeral_tokio(|_| behaviour());
        let listener_id = *listener.local_peer_id();
        let (addr, _) = listener.listen().with_memory_addr_external().await;
        tokio::spawn(async move {
            loop {
                if let SwarmEvent::Behaviour(Event::Message {
                    message: Message::Request { channel, .. },
                    ..
                }) = listener.select_next_some().await
                {
                    listener.behaviour_mut().send_response(channel, ()).unwrap();
                }
            }
        });

        let mut dialer = Swarm::new_ephemeral_tokio(|_| Composed::new());
        let send_request = |dialer: &mut Swarm<Composed>| {
            dialer
                .behaviour_mut()
                .request_response
                .send_request_with_addresses(&listener_id, (), vec![addr.clone()])
        };

        // The first connection is denied, which fails the request.
        let denied_request = send_request(&mut dialer);
        let failed_request = dialer
            .wait(|event| match event {
                SwarmEvent::Behaviour(ComposedEvent::RequestResponse(Event::OutboundFailure {
                    request_id,
                    error: OutboundFailure::DialFailure,
                    ..
                })) => Some(request_id),
                _ => None,
            })
            .await;
        assert_eq!(failed_request, denied_request);

        // The next request dials again and succeeds.
        let request = send_request(&mut dialer);
        let answered_request = dialer
            .wait(|event| match event {
                SwarmEvent::Behaviour(ComposedEvent::RequestResponse(Event::Message {
                    message: Message::Response { request_id, .. },
                    ..
                })) => Some(request_id),
                _ => None,
            })
            .await;
        assert_eq!(answered_request, request);

        // Closing the only real connection must not panic.
        dialer.disconnect_peer_id(listener_id).unwrap();
        dialer
            .wait(|event| matches!(event, SwarmEvent::ConnectionClosed { .. }).then_some(()))
            .await;
        assert!(
            !dialer
                .behaviour()
                .request_response
                .is_connected(&listener_id)
        );
    }

    #[tokio::test]
    async fn denied_inbound_connection() {
        let mut listener = Swarm::new_ephemeral_tokio(|_| Composed::new());
        let (addr, _) = listener.listen().with_memory_addr_external().await;

        let mut dialer = Swarm::new_ephemeral_tokio(|_| behaviour());
        let dialer_id = *dialer.local_peer_id();
        dialer.dial(addr.clone()).unwrap();
        tokio::spawn(async move {
            dialer
                .wait(|event| matches!(event, SwarmEvent::ConnectionClosed { .. }).then_some(()))
                .await;
            dialer.dial(addr).unwrap();
            dialer.loop_on_next().await;
        });

        listener
            .wait(|event| matches!(event, SwarmEvent::IncomingConnectionError { .. }).then_some(()))
            .await;
        assert!(
            !listener
                .behaviour()
                .request_response
                .is_connected(&dialer_id)
        );

        listener
            .wait(|event| matches!(event, SwarmEvent::ConnectionEstablished { .. }).then_some(()))
            .await;
        assert!(
            listener
                .behaviour()
                .request_response
                .is_connected(&dialer_id)
        );

        // Closing the only real connection must not panic.
        listener.disconnect_peer_id(dialer_id).unwrap();
        listener
            .wait(|event| matches!(event, SwarmEvent::ConnectionClosed { .. }).then_some(()))
            .await;
        assert!(
            !listener
                .behaviour()
                .request_response
                .is_connected(&dialer_id)
        );
    }
}

/// If a connection closes before its handler has sent the queued requests, each of them must still
/// fail exactly once with `OutboundFailure::ConnectionClosed`.
#[test]
fn connection_closed_before_queued_requests_are_sent() {
    let mut behaviour = behaviour();
    let peer = PeerId::random();
    let endpoint = dialer_endpoint();
    let connection_id = ConnectionId::new_unchecked(1);

    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);

    // Not connected: the request is queued and the peer is dialed.
    let request_id = behaviour.send_request(&peer, ());
    assert!(matches!(
        behaviour.poll(&mut cx),
        Poll::Ready(ToSwarm::Dial { .. })
    ));

    // The connection is established but its task ends before the queued request is sent.
    drop(
        behaviour
            .handle_established_outbound_connection(
                connection_id,
                peer,
                endpoint.get_remote_address(),
                Endpoint::Dialer,
                PortUse::Reuse,
            )
            .unwrap(),
    );
    behaviour.on_swarm_event(FromSwarm::ConnectionEstablished(ConnectionEstablished {
        peer_id: peer,
        connection_id,
        endpoint: &endpoint,
        failed_addresses: &[],
        other_established: 0,
    }));
    behaviour.on_swarm_event(FromSwarm::ConnectionClosed(ConnectionClosed {
        peer_id: peer,
        connection_id,
        endpoint: &endpoint,
        cause: None,
        remaining_established: 0,
    }));

    // The request is reported as failed, exactly once.
    match behaviour.poll(&mut cx) {
        Poll::Ready(ToSwarm::GenerateEvent(request_response::Event::OutboundFailure {
            peer: failed_peer,
            connection_id: failed_connection,
            request_id: failed_request,
            error: request_response::OutboundFailure::ConnectionClosed,
        })) => {
            assert_eq!(failed_peer, peer);
            assert_eq!(failed_connection, connection_id);
            assert_eq!(failed_request, request_id);
        }
        _ => panic!("expected OutboundFailure::ConnectionClosed for the queued request"),
    }

    assert!(behaviour.poll(&mut cx).is_pending());
}
