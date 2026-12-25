// Copyright 2019 Parity Technologies (UK) Ltd.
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

//! Integration tests for the `Ping` network behaviour.

use std::{num::NonZeroU8, time::Duration};

use libp2p_core::{Transport as _, muxing::StreamMuxerBox};
use libp2p_identity::Keypair;
use libp2p_ping as ping;
use libp2p_swarm::{Config, Swarm, SwarmEvent, dummy};
use libp2p_swarm_test::SwarmExt;
use quickcheck::*;

#[tokio::test]
async fn ping_pong() {
    fn prop(count: NonZeroU8) {
        let cfg = ping::Config::new().with_interval(Duration::from_millis(10));

        let mut swarm1 = Swarm::new_ephemeral_tokio(|_| ping::Behaviour::new(cfg.clone()));
        let mut swarm2 = Swarm::new_ephemeral_tokio(|_| ping::Behaviour::new(cfg.clone()));

        tokio::spawn(async move {
            swarm1.listen().with_memory_addr_external().await;
            swarm2.connect(&mut swarm1).await;

            for _ in 0..count.get() {
                let ([e1], [e2]): ([ping::Event; 1], [ping::Event; 1]) =
                    libp2p_swarm_test::drive(&mut swarm1, &mut swarm2).await;

                assert_eq!(&e1.peer, swarm2.local_peer_id());
                assert_eq!(&e2.peer, swarm1.local_peer_id());

                assert_ping_rtt_less_than_50ms(e1);
                assert_ping_rtt_less_than_50ms(e2);
            }
        });
    }

    QuickCheck::new().tests(10).quickcheck(prop as fn(_))
}

fn assert_ping_rtt_less_than_50ms(e: ping::Event) {
    let rtt = e.result.expect("a ping success");

    assert!(rtt < Duration::from_millis(50))
}

/// Over QUIC, a stream only wakes the task that waits to read from it. The listener's own ping
/// timer never fires here, so nothing else wakes its handler.
#[tokio::test]
async fn answers_consecutive_pings_over_quic() {
    let mut listener = new_quic_swarm(Duration::from_secs(3600));
    let mut dialer = new_quic_swarm(Duration::from_millis(10));

    listener
        .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
        .unwrap();
    let addr = listener
        .wait(|e| match e {
            SwarmEvent::NewListenAddr { address, .. } => Some(address),
            _ => None,
        })
        .await;
    tokio::spawn(listener.loop_on_next());
    dialer.dial(addr).unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        for _ in 0..10 {
            dialer
                .wait(|e| match e {
                    SwarmEvent::Behaviour(ping::Event { result, .. }) => Some(result),
                    _ => None,
                })
                .await
                .expect("a ping success");
        }
    })
    .await
    .expect("every ping to be answered without delay");
}

fn new_quic_swarm(interval: Duration) -> Swarm<ping::Behaviour> {
    let keypair = Keypair::generate_ed25519();
    let transport = libp2p_quic::tokio::Transport::new(libp2p_quic::Config::new(&keypair))
        .map(|(peer, muxer), _| (peer, StreamMuxerBox::new(muxer)))
        .boxed();

    Swarm::new(
        transport,
        ping::Behaviour::new(ping::Config::new().with_interval(interval)),
        keypair.public().to_peer_id(),
        Config::with_tokio_executor(),
    )
}

#[tokio::test]
async fn unsupported_doesnt_fail() {
    let mut swarm1 = Swarm::new_ephemeral_tokio(|_| dummy::Behaviour);
    let mut swarm2 = Swarm::new_ephemeral_tokio(|_| ping::Behaviour::new(ping::Config::new()));

    let result = {
        swarm1.listen().with_memory_addr_external().await;
        swarm2.connect(&mut swarm1).await;
        let swarm1_peer_id = *swarm1.local_peer_id();
        tokio::spawn(swarm1.loop_on_next());

        loop {
            match swarm2.next_swarm_event().await {
                SwarmEvent::Behaviour(ping::Event {
                    result: Err(ping::Failure::Unsupported),
                    ..
                }) => {
                    swarm2.disconnect_peer_id(swarm1_peer_id).unwrap();
                }
                SwarmEvent::ConnectionClosed { cause: Some(e), .. } => {
                    break Err(e);
                }
                SwarmEvent::ConnectionClosed { cause: None, .. } => {
                    break Ok(());
                }
                _ => {}
            }
        }
    };

    result.expect("node with ping should not fail connection due to unsupported protocol");
}
