use std::{io, pin::pin};

use futures::{AsyncReadExt as _, AsyncWriteExt as _, FutureExt as _, StreamExt as _};
use libp2p_identity::PeerId;
use libp2p_stream as stream;
use libp2p_swarm::{
    ConnectionId, DialError, DialFailure, FromSwarm, NetworkBehaviour as _, StreamProtocol, Swarm,
    dial_opts::PeerCondition,
};
use libp2p_swarm_test::SwarmExt as _;
use stream::OpenStreamError;

const PROTOCOL: StreamProtocol = StreamProtocol::new("/test");

#[tokio::test]
#[tracing_test::traced_test]
async fn dropping_incoming_streams_deregisters() {
    let mut swarm1 = Swarm::new_ephemeral_tokio(|_| stream::Behaviour::new());
    let mut swarm2 = Swarm::new_ephemeral_tokio(|_| stream::Behaviour::new());

    let mut control = swarm1.behaviour().new_control();
    let mut incoming = swarm2.behaviour().new_control().accept(PROTOCOL).unwrap();

    swarm2.listen().with_memory_addr_external().await;
    swarm1.connect(&mut swarm2).await;

    let swarm2_peer_id = *swarm2.local_peer_id();

    let handle = tokio::spawn(async move {
        while let Some((_, mut stream)) = incoming.next().await {
            stream.write_all(&[42]).await.unwrap();
            stream.close().await.unwrap();
        }
    });
    tokio::spawn(swarm1.loop_on_next());
    tokio::spawn(swarm2.loop_on_next());

    let mut stream = control.open_stream(swarm2_peer_id, PROTOCOL).await.unwrap();

    let mut buf = [0u8; 1];
    stream.read_exact(&mut buf).await.unwrap();
    assert_eq!([42], buf);

    handle.abort();
    let _ = handle.await;

    let error = control
        .open_stream(swarm2_peer_id, PROTOCOL)
        .await
        .unwrap_err();
    assert!(matches!(error, OpenStreamError::UnsupportedProtocol(_)));
}

#[tokio::test]
async fn dial_errors_are_propagated() {
    let swarm1 = Swarm::new_ephemeral_tokio(|_| stream::Behaviour::new());

    let mut control = swarm1.behaviour().new_control();
    tokio::spawn(swarm1.loop_on_next());

    let error = control
        .open_stream(PeerId::random(), PROTOCOL)
        .await
        .unwrap_err();

    let OpenStreamError::Io(e) = error else {
        panic!("Unexpected error: {error}")
    };

    assert_eq!(e.kind(), io::ErrorKind::NotConnected);
    assert_eq!("Dial error: no addresses for peer.", e.to_string());
}

#[test]
fn aborted_dial_fails_pending_stream() {
    assert_dial_failure_is_propagated(DialError::Aborted);
}

#[test]
fn local_peer_dial_fails_pending_stream() {
    assert_dial_failure_is_propagated(DialError::LocalPeerId {
        address: "/memory/42".parse().unwrap(),
    });
}

fn assert_dial_failure_is_propagated(error: DialError) {
    let mut behaviour = stream::Behaviour::new();
    let mut control = behaviour.new_control();
    let peer = PeerId::random();
    let mut open = pin!(control.open_stream(peer, PROTOCOL));
    assert!(open.as_mut().now_or_never().is_none());

    let mut report_failure = |id, error: &DialError| {
        behaviour.on_swarm_event(FromSwarm::DialFailure(DialFailure {
            peer_id: Some(peer),
            connection_id: ConnectionId::new_unchecked(id),
            error,
        }));
    };

    // Skipping a second dial should keep the request waiting for the first one.
    report_failure(
        2,
        &DialError::DialPeerConditionFalse(PeerCondition::DisconnectedAndNotDialing),
    );
    assert!(open.as_mut().now_or_never().is_none());

    report_failure(1, &error);
    let result = open
        .now_or_never()
        .expect("dial failure must resolve the pending stream");
    let OpenStreamError::Io(e) = result.unwrap_err() else {
        panic!("expected an I/O error");
    };
    assert_eq!(e.kind(), io::ErrorKind::NotConnected);
    assert_eq!(e.to_string(), error.to_string());
}
