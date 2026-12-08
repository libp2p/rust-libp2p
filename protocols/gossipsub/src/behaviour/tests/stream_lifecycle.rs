// Copyright 2020 Sigma Prime Pty Ltd.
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

//! Tests for what happens when a gossipsub stream ends while the connection stays up.
//!
//! When the stream we opened ends, the handler opens a new one.
//!
//! The node under test runs the real [`Behaviour`] and [`Handler`](crate::handler::Handler) in a
//! real swarm. The remote is a scripted peer: a swarm with only [`libp2p_stream`], which opens,
//! writes, closes and resets `/meshsub/1.1.0` streams by hand.
//!
//! Both swarms get a long idle timeout, so the connection never closes for being idle. That stands
//! in for an application whose other protocols keep the connection open.

use std::{future::Future, pin::pin, time::Duration};

use asynchronous_codec::FramedRead;
use futures::{AsyncWriteExt, StreamExt};
use libp2p_core::{
    Multiaddr, Transport as _, multiaddr::Protocol, transport::MemoryTransport, upgrade::Version,
};
use libp2p_identity::{Keypair, PeerId};
use libp2p_stream as stream;
use libp2p_swarm::{NetworkBehaviour, Stream, StreamProtocol, Swarm, SwarmEvent};
use libp2p_swarm_test::SwarmExt as _;
use prost::Message as _;

use crate::{
    Behaviour, Config, ConfigBuilder, Event, IdentTopic as Topic, MessageAuthenticity,
    PublishError, rpc_proto::proto,
};

/// The only protocol the scripted remote speaks.
const MESHSUB: StreamProtocol = StreamProtocol::new("/meshsub/1.1.0");

const HEARTBEAT: Duration = Duration::from_millis(50);

/// No single step of a test may take longer than this.
const STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// How often [`Node::drive_publishing`] publishes.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(5);

/// The topic the node under test subscribes to.
const TOPIC: &str = "t";

fn config() -> ConfigBuilder {
    let mut builder = ConfigBuilder::default();
    builder
        .heartbeat_initial_delay(HEARTBEAT)
        .heartbeat_interval(HEARTBEAT);
    builder
}

fn new_swarm<B: NetworkBehaviour>(behaviour: impl FnOnce(Keypair) -> B) -> Swarm<B> {
    let identity = Keypair::generate_ed25519();
    let peer_id = identity.public().to_peer_id();

    let transport = MemoryTransport::default()
        .upgrade(Version::V1)
        .authenticate(libp2p_plaintext::Config::new(&identity))
        .multiplex(libp2p_yamux::Config::default())
        .boxed();

    Swarm::new(
        transport,
        behaviour(identity),
        peer_id,
        libp2p_swarm::Config::with_tokio_executor()
            .with_idle_connection_timeout(Duration::from_secs(3600)),
    )
}

async fn listen<B>(swarm: &mut Swarm<B>)
where
    B: NetworkBehaviour + Send,
    B::ToSwarm: std::fmt::Debug,
{
    swarm
        .listen_on(Multiaddr::empty().with(Protocol::Memory(0)))
        .unwrap();
    let address = swarm
        .wait(|event| match event {
            SwarmEvent::NewListenAddr { address, .. } => Some(address),
            _ => None,
        })
        .await;
    swarm.add_external_address(address);
}

/// A gossipsub node in a real swarm, with a record of every event it gave the application.
struct Node {
    swarm: Swarm<Behaviour>,
    /// Every gossipsub event since the last `events.clear()`.
    events: Vec<Event>,
    /// Number of connections that closed.
    connections_closed: usize,
    /// Makes every published payload unique.
    published: u64,
}

impl Node {
    fn new(config: Config, topics: &[&str]) -> Self {
        let swarm = new_swarm(|key| {
            let mut behaviour: Behaviour =
                Behaviour::new(MessageAuthenticity::Signed(key), config).unwrap();
            for topic in topics {
                behaviour.subscribe(&Topic::new(*topic)).unwrap();
            }
            behaviour
        });
        Self {
            swarm,
            events: Vec::new(),
            connections_closed: 0,
            published: 0,
        }
    }

    fn peer_id(&self) -> PeerId {
        *self.swarm.local_peer_id()
    }

    fn record(&mut self, event: SwarmEvent<Event>) {
        match event {
            SwarmEvent::Behaviour(event) => self.events.push(event),
            SwarmEvent::ConnectionClosed { .. } => self.connections_closed += 1,
            _ => {}
        }
    }

    /// Polls the swarm until `fut` resolves and records the events on the way.
    async fn drive<T>(&mut self, fut: impl Future<Output = T>) -> T {
        let mut fut = pin!(fut);
        let mut timeout = pin!(tokio::time::sleep(STEP_TIMEOUT));
        loop {
            tokio::select! {
                output = &mut fut => return output,
                event = self.swarm.select_next_some() => self.record(event),
                () = &mut timeout => panic!("step did not finish within {STEP_TIMEOUT:?}"),
            }
        }
    }

    /// Polls the swarm until an event matching `predicate` has been recorded.
    async fn drive_until_event(&mut self, predicate: impl Fn(&Event) -> bool) {
        let mut timeout = pin!(tokio::time::sleep(STEP_TIMEOUT));
        while !self.events.iter().any(&predicate) {
            tokio::select! {
                event = self.swarm.select_next_some() => self.record(event),
                () = &mut timeout => panic!(
                    "no matching event within {STEP_TIMEOUT:?}, got {:?}", self.events
                ),
            }
        }
    }

    /// Like [`Node::drive`], but also publishes a fresh message on [`TOPIC`] every few
    /// milliseconds, so that the handler always has something to send.
    async fn drive_publishing<T>(&mut self, fut: impl Future<Output = T>) -> T {
        let mut fut = pin!(fut);
        let mut timeout = pin!(tokio::time::sleep(STEP_TIMEOUT));
        let mut publish = tokio::time::interval(PUBLISH_INTERVAL);
        loop {
            tokio::select! {
                output = &mut fut => return output,
                event = self.swarm.select_next_some() => self.record(event),
                _ = publish.tick() => {
                    // The result does not matter: a full queue is as good as a queued message.
                    let _ = self.publish(TOPIC);
                }
                () = &mut timeout => panic!("step did not finish within {STEP_TIMEOUT:?}"),
            }
        }
    }

    fn publish(&mut self, topic: &str) -> Result<crate::MessageId, PublishError> {
        self.published += 1;
        self.swarm
            .behaviour_mut()
            .publish(Topic::new(topic), self.published.to_be_bytes())
    }
}

fn subscribed_to(topic: &str) -> impl Fn(&Event) -> bool + '_ {
    move |event| matches!(event, Event::Subscribed { topic: t, .. } if t.as_str() == topic)
}

/// The scripted remote peer.
struct Remote {
    /// The node under test.
    target: PeerId,
    control: stream::Control,
    /// The streams the node under test opens to us: its outbound, our inbound.
    incoming: Option<stream::IncomingStreams>,
}

impl Remote {
    /// Opens a gossipsub stream to the node under test: its inbound substream.
    async fn open(&mut self) -> Result<Stream, stream::OpenStreamError> {
        self.control.open_stream(self.target, MESHSUB).await
    }
}

/// A node under test connected to a scripted remote.
async fn connected(config: Config, topics: &[&str]) -> (Node, Remote) {
    let mut node = Node::new(config, topics);

    let mut remote = new_swarm(|_| stream::Behaviour::new());
    let mut control = remote.behaviour().new_control();
    // Register before connecting: the node under test opens its stream right away.
    let incoming = control.accept(MESHSUB).unwrap();

    listen(&mut remote).await;
    node.swarm.connect(&mut remote).await;

    let scripted = Remote {
        target: node.peer_id(),
        control,
        incoming: Some(incoming),
    };
    tokio::spawn(remote.loop_on_next());

    (node, scripted)
}

fn subscribe(topics: &[&str]) -> proto::Rpc {
    proto::Rpc {
        subscriptions: topics
            .iter()
            .map(|topic| proto::rpc::SubOpts {
                subscribe: Some(true),
                topic_id: Some(topic.to_string()),
                requests_partial: None,
                supports_partial: None,
            })
            .collect(),
        publish: Vec::new(),
        control: None,
        partial: None,
    }
}

/// One RPC as it goes on the wire: a varint length prefix and the protobuf.
fn frame(rpc: &proto::Rpc) -> Vec<u8> {
    rpc.encode_length_delimited_to_vec()
}

async fn write(stream: &mut Stream, bytes: &[u8]) -> std::io::Result<()> {
    stream.write_all(bytes).await?;
    stream.flush().await
}

async fn send(stream: &mut Stream, rpc: proto::Rpc) -> std::io::Result<()> {
    write(stream, &frame(&rpc)).await
}

/// The remote resets the stream the node under test writes on, once.
///
/// The write fails, the handler drops the stream and opens a new one by itself. It used to wait
/// until something unrelated woke the connection, such as an inbound RPC. Here the remote sends
/// nothing after the reset.
#[tokio::test]
async fn outbound_stream_is_reopened_after_the_remote_resets_it() {
    let (mut node, mut remote) = connected(config().build().unwrap(), &[TOPIC]).await;
    let mut incoming = remote.incoming.take().unwrap();

    let mut inbound = node.drive(remote.open()).await.unwrap();
    node.drive(send(&mut inbound, subscribe(&[TOPIC])))
        .await
        .unwrap();
    node.drive_until_event(subscribed_to(TOPIC)).await;

    let (_, first) = node.drive(incoming.next()).await.unwrap();
    drop(first);

    // The node notices the reset when it writes.
    let (_, second) = node.drive_publishing(incoming.next()).await.unwrap();

    // The new stream carries what the node publishes from now on.
    let codec = prost_codec::Codec::<proto::Rpc>::new(1 << 22);
    let mut frames = FramedRead::new(second, codec);
    let rpc = node
        .drive_publishing(frames.next())
        .await
        .expect("an RPC on the new stream")
        .unwrap();
    assert_eq!(rpc.publish[0].topic, TOPIC);
}
