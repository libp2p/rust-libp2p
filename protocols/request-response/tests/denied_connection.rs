use std::{
    collections::VecDeque,
    io, iter,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use futures::prelude::*;
use libp2p_core::{Endpoint, Multiaddr, transport::PortUse};
use libp2p_identity::PeerId;
use libp2p_request_response::{self as request_response, Codec, OutboundFailure, ProtocolSupport};
use libp2p_swarm::{
    ConnectionDenied, ConnectionId, DialError, ListenError, NetworkBehaviour, StreamProtocol,
    Swarm, SwarmEvent, THandler, THandlerInEvent, THandlerOutEvent, ToSwarm,
    behaviour::FromSwarm,
    dial_opts::{DialOpts, PeerCondition},
};
use libp2p_swarm_test::SwarmExt;

#[derive(Clone, Default)]
struct PingCodec;

impl Codec for PingCodec {
    type Protocol = StreamProtocol;
    type Request = u32;
    type Response = u32;

    async fn read_request<T>(&mut self, _: &Self::Protocol, io: &mut T) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        let mut buf = [0u8; 4];
        io.read_exact(&mut buf).await?;
        Ok(u32::from_be_bytes(buf))
    }

    async fn read_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        let mut buf = [0u8; 4];
        io.read_exact(&mut buf).await?;
        Ok(u32::from_be_bytes(buf))
    }

    async fn write_request<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        req: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        io.write_all(&req.to_be_bytes()).await
    }

    async fn write_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        res: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        io.write_all(&res.to_be_bytes()).await
    }
}

/// A behaviour placed *after* `request_response` that can deny inbound or outbound established
/// connections, reproducing the ordering where `request_response::preload_new_handler` has
/// already registered the connection before a later behaviour rejects it.
struct ComposedBehaviour {
    request_response: request_response::Behaviour<PingCodec>,
    deny_inbound: Arc<AtomicBool>,
    deny_outbound: Arc<AtomicBool>,
}

impl ComposedBehaviour {
    fn new(
        cfg: request_response::Config,
        deny_inbound: Arc<AtomicBool>,
        deny_outbound: Arc<AtomicBool>,
    ) -> Self {
        let protocols = iter::once((StreamProtocol::new("/test/denied/1"), ProtocolSupport::Full));
        Self {
            request_response: request_response::Behaviour::new(protocols, cfg),
            deny_inbound,
            deny_outbound,
        }
    }
}

impl NetworkBehaviour for ComposedBehaviour {
    type ConnectionHandler = THandler<request_response::Behaviour<PingCodec>>;
    type ToSwarm = request_response::Event<u32, u32>;

    fn handle_established_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        let rr_handler = self
            .request_response
            .handle_established_inbound_connection(connection_id, peer, local_addr, remote_addr)?;
        if self.deny_inbound.load(Ordering::SeqCst) {
            return Err(ConnectionDenied::new("inbound denied"));
        }
        Ok(rr_handler)
    }

    fn handle_pending_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        maybe_peer: Option<PeerId>,
        addresses: &[Multiaddr],
        effective_role: Endpoint,
    ) -> Result<Vec<Multiaddr>, ConnectionDenied> {
        self.request_response.handle_pending_outbound_connection(
            connection_id,
            maybe_peer,
            addresses,
            effective_role,
        )
    }

    fn handle_established_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        addr: &Multiaddr,
        role_override: Endpoint,
        port_use: PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        let rr_handler = self
            .request_response
            .handle_established_outbound_connection(
                connection_id,
                peer,
                addr,
                role_override,
                port_use,
            )?;
        if self.deny_outbound.load(Ordering::SeqCst) {
            return Err(ConnectionDenied::new("outbound denied"));
        }
        Ok(rr_handler)
    }

    fn on_swarm_event(&mut self, event: FromSwarm) {
        self.request_response.on_swarm_event(event);
    }

    fn on_connection_handler_event(
        &mut self,
        peer_id: PeerId,
        connection_id: ConnectionId,
        event: THandlerOutEvent<Self>,
    ) {
        self.request_response
            .on_connection_handler_event(peer_id, connection_id, event);
    }

    fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        self.request_response.poll(cx)
    }
}

#[tokio::test]
#[tracing_test::traced_test]
async fn outbound_denied_connection_is_not_used_for_requests() {
    let deny_inbound = Arc::new(AtomicBool::new(false));
    let deny_outbound = Arc::new(AtomicBool::new(false));
    let cfg = request_response::Config::default().with_request_timeout(Duration::from_millis(300));

    let mut server = Swarm::new_ephemeral_tokio(|_| {
        ComposedBehaviour::new(
            cfg.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
    });
    let mut client = Swarm::new_ephemeral_tokio(|_| {
        ComposedBehaviour::new(cfg, deny_inbound.clone(), deny_outbound.clone())
    });

    let server_id = *server.local_peer_id();
    let (server_addr, _) = server.listen().with_memory_addr_external().await;

    client.connect(&mut server).await;

    // Deny any subsequent outbound connection while keeping the first connection alive.
    deny_outbound.store(true, Ordering::SeqCst);
    client
        .dial(
            DialOpts::peer_id(server_id)
                .addresses(vec![server_addr])
                .condition(PeerCondition::Always)
                .build(),
        )
        .unwrap();

    // Wait for the second connection attempt to be denied by the composed behaviour.
    loop {
        tokio::select! {
            ev = client.select_next_some() => {
                if let SwarmEvent::OutgoingConnectionError { error: DialError::Denied { .. }, .. } = ev {
                    break;
                }
            }
            _ = server.select_next_some() => {}
        }
    }

    assert!(client.behaviour().request_response.is_connected(&server_id));

    let server_task = async move {
        loop {
            if let SwarmEvent::Behaviour(request_response::Event::Message {
                message:
                    request_response::Message::Request {
                        request, channel, ..
                    },
                ..
            }) = server.select_next_some().await
            {
                server
                    .behaviour_mut()
                    .request_response
                    .send_response(channel, request)
                    .unwrap();
            }
        }
    };

    let client_task = async move {
        let mut expected = VecDeque::new();
        for i in 0..20u32 {
            let req_id = client
                .behaviour_mut()
                .request_response
                .send_request(&server_id, i);
            expected.push_back((req_id, i));
        }

        let mut received = 0usize;
        while received < 20 {
            match tokio::time::timeout(Duration::from_secs(2), client.select_next_some())
                .await
                .expect("request should not hang on refused connection")
            {
                SwarmEvent::Behaviour(request_response::Event::Message {
                    message:
                        request_response::Message::Response {
                            request_id,
                            response,
                        },
                    ..
                }) => {
                    assert!(expected.contains(&(request_id, response)));
                    received += 1;
                }
                SwarmEvent::Behaviour(request_response::Event::OutboundFailure {
                    request_id,
                    error,
                    ..
                }) => {
                    panic!("unexpected OutboundFailure for {request_id}: {error:?}");
                }
                _ => {}
            }
        }
    };

    futures::future::select(std::pin::pin!(server_task), std::pin::pin!(client_task)).await;
}

#[tokio::test]
#[tracing_test::traced_test]
async fn inbound_denied_connection_is_not_used_for_requests() {
    let deny_inbound = Arc::new(AtomicBool::new(false));
    let deny_outbound = Arc::new(AtomicBool::new(false));
    let cfg = request_response::Config::default().with_request_timeout(Duration::from_millis(300));

    let mut node_a = Swarm::new_ephemeral_tokio(|_| {
        ComposedBehaviour::new(cfg.clone(), deny_inbound.clone(), deny_outbound.clone())
    });
    let mut node_b = Swarm::new_ephemeral_tokio(|_| {
        ComposedBehaviour::new(
            cfg,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
    });

    let node_a_id = *node_a.local_peer_id();
    let node_b_id = *node_b.local_peer_id();
    let (addr_a, _) = node_a.listen().with_memory_addr_external().await;
    node_b.listen().with_memory_addr_external().await;

    // Establish first outbound connection from A to B.
    node_a.connect(&mut node_b).await;

    // Now deny inbound connections at A and have B dial A.
    deny_inbound.store(true, Ordering::SeqCst);
    node_b
        .dial(
            DialOpts::peer_id(node_a_id)
                .addresses(vec![addr_a])
                .condition(PeerCondition::Always)
                .build(),
        )
        .unwrap();

    loop {
        tokio::select! {
            ev = node_a.select_next_some() => {
                if let SwarmEvent::IncomingConnectionError { error: ListenError::Denied { .. }, .. } = ev {
                    break;
                }
            }
            _ = node_b.select_next_some() => {}
        }
    }

    assert!(node_a.behaviour().request_response.is_connected(&node_b_id));

    let responder_task = async move {
        loop {
            if let SwarmEvent::Behaviour(request_response::Event::Message {
                message:
                    request_response::Message::Request {
                        request, channel, ..
                    },
                ..
            }) = node_b.select_next_some().await
            {
                node_b
                    .behaviour_mut()
                    .request_response
                    .send_response(channel, request)
                    .unwrap();
            }
        }
    };

    let requester_task = async move {
        for i in 0..20u32 {
            node_a
                .behaviour_mut()
                .request_response
                .send_request(&node_b_id, i);
        }

        let mut received = 0usize;
        while received < 20 {
            match tokio::time::timeout(Duration::from_secs(2), node_a.select_next_some())
                .await
                .expect("request should not hang on refused inbound connection")
            {
                SwarmEvent::Behaviour(request_response::Event::Message {
                    message: request_response::Message::Response { .. },
                    ..
                }) => {
                    received += 1;
                }
                SwarmEvent::Behaviour(request_response::Event::OutboundFailure {
                    request_id,
                    error,
                    ..
                }) => {
                    panic!("unexpected OutboundFailure for {request_id}: {error:?}");
                }
                _ => {}
            }
        }
    };

    futures::future::select(
        std::pin::pin!(responder_task),
        std::pin::pin!(requester_task),
    )
    .await;
}

#[tokio::test]
#[tracing_test::traced_test]
async fn preloaded_request_fails_when_outbound_connection_is_denied() {
    let deny_outbound = Arc::new(AtomicBool::new(true));
    let cfg = request_response::Config::default().with_request_timeout(Duration::from_millis(300));

    let mut server = Swarm::new_ephemeral_tokio(|_| {
        ComposedBehaviour::new(
            cfg.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
    });
    let mut client = Swarm::new_ephemeral_tokio(|_| {
        ComposedBehaviour::new(cfg, Arc::new(AtomicBool::new(false)), deny_outbound)
    });

    let server_id = *server.local_peer_id();
    let (server_addr, _) = server.listen().with_memory_addr_external().await;

    let req_id = client
        .behaviour_mut()
        .request_response
        .send_request_with_addresses(&server_id, 42, vec![server_addr]);

    tokio::spawn(server.loop_on_next());

    let (failed_id, error) = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let SwarmEvent::Behaviour(request_response::Event::OutboundFailure {
                request_id,
                error,
                ..
            }) = client.select_next_some().await
            {
                return (request_id, error);
            }
        }
    })
    .await
    .expect("OutboundFailure should be emitted for denied connection");

    assert_eq!(failed_id, req_id);
    assert!(matches!(error, OutboundFailure::DialFailure));
    assert!(!client.behaviour().request_response.is_connected(&server_id));
    assert!(
        !client
            .behaviour()
            .request_response
            .is_pending_outbound(&server_id, &req_id)
    );
}
