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

//! Tests that requests queued for a not yet connected peer survive a zero idle connection timeout.

use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use futures::prelude::*;
use libp2p_core::{
    ConnectedPoint, Endpoint, Multiaddr, Transport as _,
    transport::{MemoryTransport, PortUse},
    upgrade::Version,
};
use libp2p_identity::{Keypair, PeerId};
use libp2p_request_response as request_response;
use libp2p_request_response::{Codec, Message, ProtocolSupport};
use libp2p_swarm::{
    ConnectionHandler, ConnectionId, NetworkBehaviour, StreamProtocol, Swarm, SwarmEvent, ToSwarm,
    behaviour::{ConnectionEstablished, FromSwarm},
};
use libp2p_swarm_test::SwarmExt;

#[derive(Clone, Default)]
struct UnitCodec;

impl Codec for UnitCodec {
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

fn behaviour() -> request_response::Behaviour<UnitCodec> {
    request_response::Behaviour::with_codec(
        UnitCodec,
        std::iter::once((StreamProtocol::new("/test/1"), ProtocolSupport::Full)),
        request_response::Config::default(),
    )
}

/// Polls every task once before handing it to tokio.
///
/// On a multi-threaded runtime, a connection task may run before the swarm delivers the first
/// `NotifyHandler` to it. Polling on spawn makes that ordering deterministic.
fn eager_executor(mut task: Pin<Box<dyn Future<Output = ()> + Send>>) {
    let waker = futures::task::noop_waker();
    if task
        .as_mut()
        .poll(&mut Context::from_waker(&waker))
        .is_pending()
    {
        tokio::spawn(task);
    }
}

fn swarm_with_zero_idle_timeout() -> Swarm<request_response::Behaviour<UnitCodec>> {
    let identity = Keypair::generate_ed25519();
    let transport = MemoryTransport::default()
        .upgrade(Version::V1)
        .authenticate(libp2p_plaintext::Config::new(&identity))
        .multiplex(libp2p_yamux::Config::default())
        .boxed();

    Swarm::new(
        transport,
        behaviour(),
        PeerId::from(identity.public()),
        libp2p_swarm::Config::with_executor(eager_executor)
            .with_idle_connection_timeout(Duration::ZERO),
    )
}

/// The connection dialed for a queued request must not be considered idle before that request
/// reaches its handler. Once the request completed, the connection must be closed as idle.
#[tokio::test]
async fn queued_request_keeps_new_connection_alive() {
    let mut listener = Swarm::new_ephemeral_tokio(|_| behaviour());
    let listener_id = *listener.local_peer_id();
    let (listener_addr, _) = listener.listen().with_memory_addr_external().await;

    tokio::spawn(async move {
        loop {
            if let SwarmEvent::Behaviour(request_response::Event::Message {
                message: Message::Request { channel, .. },
                ..
            }) = listener.select_next_some().await
            {
                listener.behaviour_mut().send_response(channel, ()).unwrap();
            }
        }
    });

    let mut dialer = swarm_with_zero_idle_timeout();
    let request_id =
        dialer
            .behaviour_mut()
            .send_request_with_addresses(&listener_id, (), vec![listener_addr]);

    let mut responded = false;
    loop {
        match dialer.next_swarm_event().await {
            SwarmEvent::Behaviour(request_response::Event::Message {
                message: Message::Response { request_id: id, .. },
                ..
            }) => {
                assert_eq!(id, request_id);
                responded = true;
            }
            SwarmEvent::Behaviour(event) => panic!("unexpected event: {event:?}"),
            SwarmEvent::ConnectionClosed { .. } => {
                assert!(responded, "connection closed before the response arrived");
                break;
            }
            _ => {}
        }
    }
}

/// Every queued request reaches the handler in its own `NotifyHandler`, so the handler must keep
/// the connection alive until the last of them has arrived, not just the first.
#[test]
fn handler_keeps_connection_alive_until_last_queued_request() {
    const NUM_REQUESTS: usize = 3;

    let mut behaviour = behaviour();
    let peer = PeerId::random();
    let address: Multiaddr = "/memory/1".parse().unwrap();
    let connection_id = ConnectionId::new_unchecked(1);

    for _ in 0..NUM_REQUESTS {
        behaviour.send_request(&peer, ());
    }

    let mut handler = behaviour
        .handle_established_outbound_connection(
            connection_id,
            peer,
            &address,
            Endpoint::Dialer,
            PortUse::Reuse,
        )
        .unwrap();
    behaviour.on_swarm_event(FromSwarm::ConnectionEstablished(ConnectionEstablished {
        peer_id: peer,
        connection_id,
        endpoint: &ConnectedPoint::Dialer {
            address,
            role_override: Endpoint::Dialer,
            port_use: PortUse::Reuse,
        },
        failed_addresses: &[],
        other_established: 0,
    }));

    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut delivered = 0;
    while let Poll::Ready(event) = behaviour.poll(&mut cx) {
        if let ToSwarm::NotifyHandler { event, .. } = event {
            assert!(
                handler.connection_keep_alive(),
                "only {delivered} of {NUM_REQUESTS} queued requests were delivered"
            );
            handler.on_behaviour_event(event);
            delivered += 1;
        }
    }

    assert_eq!(delivered, NUM_REQUESTS);
    assert!(!handler.connection_keep_alive());

    // A connection without queued requests is not kept alive.
    let handler = behaviour
        .handle_established_inbound_connection(
            ConnectionId::new_unchecked(2),
            peer,
            &"/memory/1".parse().unwrap(),
            &"/memory/2".parse().unwrap(),
        )
        .unwrap();
    assert!(!handler.connection_keep_alive());
}
