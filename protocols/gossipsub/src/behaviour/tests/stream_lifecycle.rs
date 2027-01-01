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
//! When the stream we opened ends, the handler opens a new one. When the handler rejects an RPC on
//! the stream a peer opened to us, it resets that stream, so that the peer notices and opens a new
//! one.
//!
//! The behaviour is not told of either yet. Assertions that describe an outcome a fix should
//! change are marked `CURRENT`.
//!
//! The node under test runs the real [`Behaviour`] and [`Handler`](crate::handler::Handler) in a
//! real swarm. In most tests the remote is a scripted peer: a swarm with only
//! [`libp2p_stream`], which opens, writes, closes and resets `/meshsub/1.1.0` streams by hand.
//!
//! Both swarms get a long idle timeout, so the connection never closes for being idle. That stands
//! in for an application whose other protocols keep the connection open.

use std::{collections::BTreeSet, future::Future, pin::pin, time::Duration};

use asynchronous_codec::FramedRead;
use futures::{AsyncReadExt, AsyncWriteExt, SinkExt, StreamExt, channel::mpsc};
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

/// Long enough for several heartbeats, to show that mesh maintenance changes nothing either.
const SETTLE: Duration = Duration::from_millis(500);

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

    async fn drive_for(&mut self, duration: Duration) {
        self.drive(tokio::time::sleep(duration)).await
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

    /// `connected_peers[peer].topics`. Panics if the behaviour does not know the peer.
    fn topics_of(&self, peer: &PeerId) -> BTreeSet<String> {
        let details = &self.swarm.behaviour().connected_peers[peer];
        details.topics.iter().map(|t| t.to_string()).collect()
    }

    fn in_mesh(&self, topic: &str, peer: &PeerId) -> bool {
        self.swarm
            .behaviour()
            .mesh
            .get(&Topic::new(topic).hash())
            .is_some_and(|peers| peers.contains(peer))
    }

    /// The recorded events in a form that is easy to compare, sorted.
    fn event_names(&self) -> Vec<String> {
        let mut names: Vec<_> = self.events.iter().map(event_name).collect();
        names.sort();
        names
    }
}

fn event_name(event: &Event) -> String {
    match event {
        Event::Message { .. } => "Message".into(),
        #[cfg(feature = "partial-messages")]
        Event::Partial { .. } => "Partial".into(),
        Event::Subscribed { topic, .. } => format!("Subscribed({topic})"),
        Event::Unsubscribed { topic, .. } => format!("Unsubscribed({topic})"),
        Event::GossipsubNotSupported { .. } => "GossipsubNotSupported".into(),
        Event::SlowPeer { .. } => "SlowPeer".into(),
    }
}

fn subscribed_to(topic: &str) -> impl Fn(&Event) -> bool + '_ {
    move |event| matches!(event, Event::Subscribed { topic: t, .. } if t.as_str() == topic)
}

fn topics(topics: &[&str]) -> BTreeSet<String> {
    topics.iter().map(|t| t.to_string()).collect()
}

/// The scripted remote peer.
struct Remote {
    peer_id: PeerId,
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

    /// Accepts and reads every stream the node under test opens, and reports what arrives.
    fn observe_incoming(&mut self) -> mpsc::Receiver<Seen> {
        let mut incoming = self.incoming.take().expect("streams not taken yet");
        // Far more than the node under test sends in any of these tests.
        let (sender, receiver) = mpsc::channel(1024);

        tokio::spawn(async move {
            let mut index = 0;
            while let Some((_, stream)) = incoming.next().await {
                let mut sender = sender.clone();
                tokio::spawn(async move {
                    let _ = sender.send(Seen::Opened(index)).await;
                    let codec = prost_codec::Codec::<proto::Rpc>::new(1 << 22);
                    let mut frames = FramedRead::new(stream, codec);
                    while let Some(Ok(rpc)) = frames.next().await {
                        let _ = sender.send(Seen::Rpc(index, Box::new(rpc))).await;
                    }
                    let _ = sender.send(Seen::Ended(index)).await;
                });
                index += 1;
            }
        });

        receiver
    }
}

/// What the scripted remote sees on the streams the node under test opens to it.
#[expect(dead_code, reason = "no test reads this yet")]
#[derive(Debug)]
enum Seen {
    /// The n-th stream (counted from 0) was opened.
    Opened(usize),
    /// An RPC arrived on the n-th stream.
    Rpc(usize, Box<proto::Rpc>),
    /// The n-th stream ended. yamux reports a reset as an end of stream too.
    Ended(usize),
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
        peer_id: *remote.local_peer_id(),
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

/// Resolves once the other side has closed or reset its half of `stream`, whatever it wrote
/// before that.
async fn read_until_end_ignoring_data(stream: &mut Stream) {
    let mut data = Vec::new();
    let _ = stream.read_to_end(&mut data).await;
}

/// Keeps writing `rpc` until the stream refuses, which is how a reset shows on the writing side.
async fn write_until_refused(stream: &mut Stream, rpc: proto::Rpc) {
    while send(stream, rpc.clone()).await.is_ok() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Sends `bad` on a healthy inbound stream and asserts that the handler resets the stream, so
/// that the remote can tell.
///
/// CURRENT: the behaviour is not told.
async fn assert_one_frame_resets_inbound(config: Config, bad: Vec<u8>) {
    let (mut node, mut remote) = connected(config, &[TOPIC]).await;
    let peer = remote.peer_id;
    let _seen = remote.observe_incoming();

    let mut stream = node.drive(remote.open()).await.unwrap();
    node.drive(send(&mut stream, subscribe(&[TOPIC])))
        .await
        .unwrap();
    node.drive_until_event(subscribed_to(TOPIC)).await;
    node.events.clear();

    node.drive(write(&mut stream, &bad)).await.unwrap();

    // The handler drops the stream without closing it, which resets it. The remote sees its
    // writes fail, whether or not it reads from the stream that it otherwise only writes to.
    // The handler used to close its half instead. Over yamux the remote's writes then kept
    // succeeding, because yamux accepts data for a stream that was closed and dropped.
    node.drive(write_until_refused(&mut stream, subscribe(&["later"])))
        .await;
    node.drive_for(SETTLE).await;

    // CURRENT: what the remote wrote after the bad frame is lost, the old state stays, and the
    // application was told nothing. The peer is not penalised either: there is no event at all.
    assert_eq!(node.event_names(), Vec::<String>::new());
    assert_eq!(node.topics_of(&peer), topics(&[TOPIC]));
    assert!(node.in_mesh(TOPIC, &peer));
    assert_eq!(node.connections_closed, 0);
}

/// A length prefix over `max_transmit_size` is enough. The body does not have to arrive.
#[tokio::test]
async fn frame_over_max_transmit_size_resets_inbound() {
    let config = config().build().unwrap();
    let mut prefix = unsigned_varint_usize(config.max_transmit_size() + 1);
    prefix.extend_from_slice(b"the start of a body that is too long");

    assert_one_frame_resets_inbound(config, prefix).await;
}

/// `topic_id` is a protobuf `string`, so a topic that is not UTF-8 fails the decoding of the
/// whole RPC.
#[tokio::test]
async fn protobuf_decode_failure_resets_inbound() {
    // RPC { subscriptions: [ SubOpts { subscribe: true, topic_id: 0xff 0xfe } ] }
    let sub_opts = [0x08, 0x01, 0x12, 0x02, 0xff, 0xfe];
    let mut rpc = vec![0x0a, sub_opts.len() as u8];
    rpc.extend_from_slice(&sub_opts);
    let mut bad = vec![rpc.len() as u8];
    bad.extend_from_slice(&rpc);
    assert!(proto::Rpc::decode_length_delimited(&bad[..]).is_err());

    assert_one_frame_resets_inbound(config().build().unwrap(), bad).await;
}

/// `max_control_message_size` (16 KiB by default) also counts subscriptions. With the default
/// configuration a subscription list alone can exceed it, here 400 topics with names as long as
/// the ones Ethereum consensus clients use.
#[tokio::test]
async fn subscriptions_over_max_control_message_size_reset_inbound() {
    let config = config().build().unwrap();
    let names: Vec<String> = (0..400)
        .map(|i| format!("/eth2/01234567/beacon_attestation_{i:03}/ssz_snappy"))
        .collect();
    let rpc = subscribe(&names.iter().map(String::as_str).collect::<Vec<_>>());
    let bad = frame(&rpc);
    assert!(bad.len() > config.max_control_message_size());
    assert!(bad.len() < config.max_transmit_size());

    assert_one_frame_resets_inbound(config, bad).await;
}

/// The remote resets the stream the node under test writes on, once.
///
/// The handler drops the stream and opens a new one by itself. It used to notice only when a
/// write failed, and then to wait until something unrelated woke the connection, such as an
/// inbound RPC. Here the node has nothing to write and the remote sends nothing after the reset.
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

    let (_, second) = node.drive(incoming.next()).await.unwrap();

    // The new stream carries what the node publishes from now on.
    let codec = prost_codec::Codec::<proto::Rpc>::new(1 << 22);
    let mut frames = FramedRead::new(second, codec);
    let rpc = node
        .drive_publishing(async {
            loop {
                let rpc = frames.next().await.expect("the new stream to stay open");
                let rpc = rpc.unwrap();
                if !rpc.publish.is_empty() {
                    break rpc;
                }
            }
        })
        .await;
    assert_eq!(rpc.publish[0].topic, TOPIC);
}

/// The remote closes its half of the stream the node under test writes on and does not reset it.
/// rust-libp2p did that until now after it rejected an RPC.
///
/// The node reads from the stream it writes on, so it sees the end and opens a new stream. Over
/// yamux its writes would not have failed.
#[tokio::test]
async fn outbound_stream_is_reopened_after_the_remote_closes_its_half() {
    let (mut node, mut remote) = connected(config().build().unwrap(), &[TOPIC]).await;
    let mut incoming = remote.incoming.take().unwrap();

    let (_, mut first) = node.drive(incoming.next()).await.unwrap();
    node.drive(first.close()).await.unwrap();

    let second = node.drive(incoming.next()).await;
    assert!(second.is_some());

    // The node closed the old stream in return.
    node.drive(read_until_end_ignoring_data(&mut first)).await;
}

/// Two real gossipsub nodes. `b` is healthy but configured for larger messages than `a` accepts,
/// so one of its RPCs is rejected by `a`.
///
/// `a` resets the stream, `b` notices and opens a new one, and what `b` sends from then on
/// arrives. Before, `a` heard nothing more from `b` for the rest of the connection, neither
/// messages nor subscription changes, and neither node noticed.
#[tokio::test]
async fn one_rejected_rpc_costs_a_stream_and_not_the_link() {
    let mut a = Node::new(config().build().unwrap(), &[TOPIC]);
    let mut b = Node::new(
        config().max_transmit_size(1 << 20).build().unwrap(),
        &[TOPIC],
    );
    let (a_id, b_id) = (a.peer_id(), b.peer_id());

    listen(&mut b.swarm).await;
    a.swarm.connect(&mut b.swarm).await;

    drive_both(&mut a, &mut b, SETTLE).await;
    assert_eq!(a.topics_of(&b_id), topics(&[TOPIC]));
    assert_eq!(b.topics_of(&a_id), topics(&[TOPIC]));
    assert!(a.in_mesh(TOPIC, &b_id));

    // A message that arrives, to show that the link works.
    b.publish(TOPIC).unwrap();
    drive_both(&mut a, &mut b, SETTLE).await;
    assert_eq!(
        a.event_names(),
        ["Message", &format!("Subscribed({TOPIC})")]
    );

    // One RPC that is fine for `b` and too large for `a`.
    b.swarm
        .behaviour_mut()
        .publish(Topic::new(TOPIC), vec![0; 100_000])
        .unwrap();
    drive_both(&mut a, &mut b, SETTLE).await;
    a.events.clear();
    b.events.clear();

    // `b` publishes a message of ordinary size, joins "u" and leaves the topic they share.
    b.publish(TOPIC).unwrap();
    assert!(b.swarm.behaviour_mut().subscribe(&Topic::new("u")).unwrap());
    assert!(b.swarm.behaviour_mut().unsubscribe(&Topic::new(TOPIC)));
    drive_both(&mut a, &mut b, SETTLE).await;

    // `a` got all of it.
    assert_eq!(
        a.event_names(),
        [
            "Message",
            "Subscribed(u)",
            &format!("Unsubscribed({TOPIC})")
        ]
    );
    assert_eq!(a.topics_of(&b_id), topics(&["u"]));
    assert!(!a.in_mesh(TOPIC, &b_id));

    // The connection is the same one, and neither application had anything to do.
    assert_eq!(a.connections_closed, 0);
    assert_eq!(b.connections_closed, 0);
    assert_eq!(b.event_names(), Vec::<String>::new());
    assert_eq!(b.topics_of(&a_id), topics(&[TOPIC]));
}

async fn drive_both(a: &mut Node, b: &mut Node, duration: Duration) {
    let mut sleep = pin!(tokio::time::sleep(duration));
    loop {
        tokio::select! {
            event = a.swarm.select_next_some() => a.record(event),
            event = b.swarm.select_next_some() => b.record(event),
            () = &mut sleep => return,
        }
    }
}

fn unsigned_varint_usize(value: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    prost::encoding::encode_varint(value as u64, &mut bytes);
    bytes
}
