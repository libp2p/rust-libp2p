use std::io;

use futures::{AsyncReadExt as _, AsyncWriteExt as _, StreamExt as _};
use libp2p_identity::PeerId;
use libp2p_stream as stream;
use libp2p_swarm::{StreamProtocol, Swarm};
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

#[tokio::test]
#[tracing_test::traced_test]
async fn accept_with_buffer_queues_concurrent_inbound_streams() {
    const BURST: usize = 16;

    let mut swarm1 = Swarm::new_ephemeral_tokio(|_| stream::Behaviour::new());
    let mut swarm2 = Swarm::new_ephemeral_tokio(|_| stream::Behaviour::new());

    let control = swarm1.behaviour().new_control();
    let mut incoming = swarm2
        .behaviour()
        .new_control()
        .accept_with_buffer(PROTOCOL, BURST)
        .unwrap();

    swarm2.listen().with_memory_addr_external().await;
    swarm1.connect(&mut swarm2).await;

    let swarm1_peer_id = *swarm1.local_peer_id();
    let swarm2_peer_id = *swarm2.local_peer_id();

    tokio::spawn(swarm1.loop_on_next());
    tokio::spawn(swarm2.loop_on_next());

    // Open a burst of concurrent streams while nobody is polling `incoming`.
    let mut opened = futures::future::try_join_all((0..BURST).map(|i| {
        let mut control = control.clone();
        async move {
            let mut s = control.open_stream(swarm2_peer_id, PROTOCOL).await?;
            s.write_all(&[i as u8]).await?;
            s.close().await?;
            Ok::<_, OpenStreamError>(s)
        }
    }))
    .await
    .unwrap();

    // Now drain `incoming`; every stream in the burst must have been queued without drops.
    let mut received = Vec::with_capacity(BURST);
    for _ in 0..BURST {
        let (peer, mut s) = incoming
            .next()
            .await
            .expect("all buffered streams should arrive");
        assert_eq!(peer, swarm1_peer_id);
        let mut byte = [0u8; 1];
        s.read_exact(&mut byte).await.unwrap();
        received.push(byte[0]);
    }
    received.sort_unstable();
    assert_eq!(received, (0..BURST as u8).collect::<Vec<_>>());
    opened.clear();
}
