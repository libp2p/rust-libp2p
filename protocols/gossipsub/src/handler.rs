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

use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use asynchronous_codec::Framed;
use futures::{StreamExt, future::Either, prelude::*};
use futures_timer::Delay;
use libp2p_core::{PeerId, upgrade::DeniedUpgrade};
use libp2p_swarm::{
    Stream,
    handler::{
        ConnectionEvent, ConnectionHandler, ConnectionHandlerEvent, DialUpgradeError,
        FullyNegotiatedInbound, FullyNegotiatedOutbound, StreamUpgradeError, SubstreamProtocol,
    },
};
#[cfg(feature = "metrics")]
use prometheus_client::metrics::counter::Counter;
use web_time::Instant;

use crate::{
    ValidationError,
    protocol::{GossipsubCodec, ProtocolConfig},
    queue::Queue,
    rpc_proto::proto,
    types::{ControlAction, IDontWant, PeerKind, RawMessage, RpcIn, RpcOut},
};

/// The event emitted by the Handler. This informs the behaviour of various events created
/// by the handler.
#[derive(Debug)]
pub enum HandlerEvent {
    /// A GossipsubRPC message has been received. This also contains a list of invalid messages (if
    /// any) that were received.
    Message {
        /// The GossipsubRPC message excluding any invalid messages.
        rpc: RpcIn,
        /// Any invalid messages that were received in the RPC, along with the associated
        /// validation error.
        invalid_messages: Vec<(RawMessage, ValidationError)>,
    },
    /// An inbound or outbound substream has been established with the peer and this informs over
    /// which protocol. This message only occurs once per connection.
    PeerKind(PeerKind),
    /// A message to be published was dropped because it could not be sent in time.
    MessageDropped(RpcOut),
}

/// A message sent from the behaviour to the handler.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum HandlerIn {
    /// The peer has joined the mesh.
    JoinedMesh,
    /// The peer has left the mesh.
    LeftMesh,
}

/// The maximum number of inbound or outbound substreams attempts we allow within
/// [`SUBSTREAM_ATTEMPTS_WINDOW`].
///
/// Gossipsub is supposed to have a single long-lived inbound and outbound substream. On failure we
/// attempt to recreate these. This imposes an upper bound of new substreams before we consider the
/// connection faulty and disable the handler. This also prevents against potential substream
/// creation loops.
const MAX_SUBSTREAM_ATTEMPTS: usize = 5;

/// The time span over which substream attempts are counted.
///
/// A substream that is replaced now and then over the life of a long connection is not a sign of
/// a faulty connection, so attempts older than this are forgotten.
const SUBSTREAM_ATTEMPTS_WINDOW: Duration = Duration::from_secs(60);

/// How long we wait before the first new outbound substream after one was lost or could not be
/// established. The wait doubles with every further attempt within
/// [`SUBSTREAM_ATTEMPTS_WINDOW`].
const OUTBOUND_RETRY_DELAY: Duration = Duration::from_millis(100);

/// The times of the recent substream attempts in one direction.
#[derive(Default)]
struct SubstreamAttempts {
    /// The attempts within [`SUBSTREAM_ATTEMPTS_WINDOW`], oldest first.
    recent: VecDeque<Instant>,
}

impl SubstreamAttempts {
    /// Records an attempt made at `now` and returns the number of attempts within the window,
    /// this one included.
    fn record(&mut self, now: Instant) -> usize {
        while self
            .recent
            .front()
            .is_some_and(|attempt| now.duration_since(*attempt) > SUBSTREAM_ATTEMPTS_WINDOW)
        {
            self.recent.pop_front();
        }
        self.recent.push_back(now);
        self.recent.len()
    }

    /// How long to wait before the next outbound attempt.
    fn retry_delay(&self) -> Duration {
        let doublings = self.recent.len().saturating_sub(1).min(16) as u32;
        OUTBOUND_RETRY_DELAY * 2u32.pow(doublings)
    }
}

#[allow(clippy::large_enum_variant)]
pub enum Handler {
    Enabled(EnabledHandler),
    Disabled(DisabledHandler),
}

/// Protocol Handler that manages a single long-lived substream with a peer.
pub struct EnabledHandler {
    /// Remote `PeerId` for this `ConnectionHandler`.
    peer_id: PeerId,

    /// Upgrade configuration for the gossipsub protocol.
    listen_protocol: ProtocolConfig,

    /// The single long-lived outbound substream.
    outbound_substream: Option<OutboundSubstreamState>,

    /// The single long-lived inbound substream.
    inbound_substream: Option<InboundSubstreamState>,

    /// Queue of dispatched Rpc messages to send.
    message_queue: Queue,

    /// Flag indicating that an outbound substream is being established to prevent duplicate
    /// requests.
    outbound_substream_establishing: bool,

    /// Whether this handler had an outbound substream and lost it. If so it opens a new one
    /// without waiting for something to send.
    outbound_substream_lost: bool,

    /// The wait before the next outbound substream may be requested.
    outbound_retry: Option<Delay>,

    /// The recent outbound substreams we have requested.
    outbound_substream_attempts: SubstreamAttempts,

    /// The recent inbound substreams that have been created by the peer.
    inbound_substream_attempts: SubstreamAttempts,

    /// The type of peer this handler is associated to.
    peer_kind: Option<PeerKind>,

    /// Keeps track on whether we have sent the peer kind to the behaviour.
    // NOTE: Use this flag rather than checking the substream count each poll.
    peer_kind_sent: bool,

    last_io_activity: Instant,

    /// Keeps track of whether this connection is for a peer in the mesh. This is used to make
    /// decisions about the keep alive state for this connection.
    in_mesh: bool,

    #[cfg(feature = "metrics")]
    removed_queued_messages: Option<Counter>,
}

pub enum DisabledHandler {
    /// If the peer doesn't support the gossipsub protocol we do not immediately disconnect.
    /// Rather, we disable the handler and prevent any incoming or outgoing substreams from being
    /// established.
    ProtocolUnsupported {
        /// Keeps track on whether we have sent the peer kind to the behaviour.
        peer_kind_sent: bool,
    },
    /// The maximum number of inbound or outbound substream attempts have happened and thereby the
    /// handler has been disabled.
    MaxSubstreamAttempts,
}

/// State of the inbound substream, opened either by us or by the remote.
enum InboundSubstreamState {
    /// Waiting for a message from the remote. The idle state for an inbound substream.
    WaitingInput(Framed<Stream, GossipsubCodec>),
    /// The substream is being closed.
    Closing(Framed<Stream, GossipsubCodec>),
    /// An error occurred during processing.
    Poisoned,
}

/// State of the outbound substream, opened either by us or by the remote.
enum OutboundSubstreamState {
    /// Waiting for the user to send a message. The idle state for an outbound substream.
    WaitingOutput(Framed<Stream, GossipsubCodec>),
    /// Waiting to send a message to the remote.
    PendingSend(Framed<Stream, GossipsubCodec>, Box<proto::Rpc>),
    /// Waiting to flush the substream so that the data arrives to the remote.
    PendingFlush(Framed<Stream, GossipsubCodec>),
    /// An error occurred during processing.
    Poisoned,
}

impl OutboundSubstreamState {
    fn substream_mut(&mut self) -> Option<&mut Framed<Stream, GossipsubCodec>> {
        match self {
            OutboundSubstreamState::WaitingOutput(substream)
            | OutboundSubstreamState::PendingSend(substream, _)
            | OutboundSubstreamState::PendingFlush(substream) => Some(substream),
            OutboundSubstreamState::Poisoned => None,
        }
    }
}

impl Handler {
    /// Builds a new [`Handler`].
    pub(crate) fn new(
        peer_id: PeerId,
        protocol_config: ProtocolConfig,
        message_queue: Queue,
        #[cfg(feature = "metrics")] removed_queued_messages: Option<Counter>,
    ) -> Self {
        Handler::Enabled(EnabledHandler {
            peer_id,
            listen_protocol: protocol_config,
            inbound_substream: None,
            outbound_substream: None,
            outbound_substream_establishing: false,
            outbound_substream_lost: false,
            outbound_retry: None,
            outbound_substream_attempts: SubstreamAttempts::default(),
            inbound_substream_attempts: SubstreamAttempts::default(),
            message_queue,
            peer_kind: None,
            peer_kind_sent: false,
            last_io_activity: Instant::now(),
            in_mesh: false,
            #[cfg(feature = "metrics")]
            removed_queued_messages,
        })
    }
}

impl EnabledHandler {
    fn on_fully_negotiated_inbound(
        &mut self,
        (substream, peer_kind): (Framed<Stream, GossipsubCodec>, PeerKind),
    ) {
        // update the known kind of peer
        if self.peer_kind.is_none() {
            self.peer_kind = Some(peer_kind);
        }

        // new inbound substream. Replace the current one, if it exists.
        tracing::trace!("New inbound substream request");
        self.inbound_substream = Some(InboundSubstreamState::WaitingInput(substream));
    }

    fn on_fully_negotiated_outbound(
        &mut self,
        FullyNegotiatedOutbound { protocol, .. }: FullyNegotiatedOutbound<
            <Handler as ConnectionHandler>::OutboundProtocol,
        >,
    ) {
        let (substream, peer_kind) = protocol;

        // update the known kind of peer
        if self.peer_kind.is_none() {
            self.peer_kind = Some(peer_kind);
        }

        assert!(
            self.outbound_substream.is_none(),
            "Established an outbound substream with one already available"
        );
        self.outbound_substream = Some(OutboundSubstreamState::WaitingOutput(substream));
        self.outbound_substream_lost = false;
    }

    /// Called when the outbound substream failed and has been dropped. The RPC that was being
    /// sent is lost.
    fn on_outbound_substream_lost(&mut self) {
        self.outbound_substream = None;
        self.outbound_substream_lost = true;
        self.retry_outbound_substream_later();
    }

    /// Makes the next request for an outbound substream wait, the longer the more attempts
    /// there were recently.
    fn retry_outbound_substream_later(&mut self) {
        let delay = self.outbound_substream_attempts.retry_delay();
        self.outbound_retry = Some(Delay::new(delay));
    }

    /// Whether an outbound substream should be requested now.
    ///
    /// If one is wanted but has to wait, this registers the waker for the end of the wait.
    fn poll_outbound_substream_wanted(&mut self, cx: &mut Context<'_>) -> bool {
        if self.outbound_substream.is_some() || self.outbound_substream_establishing {
            return false;
        }
        if !self.outbound_substream_lost && self.message_queue.is_empty() {
            return false;
        }
        if let Some(retry) = self.outbound_retry.as_mut() {
            if retry.poll_unpin(cx).is_pending() {
                return false;
            }
            self.outbound_retry = None;
        }
        true
    }

    /// Drain the ids of any received IDONTWANT control messages from the send queue.
    fn purge_received_idontwants(&mut self, event: &HandlerEvent) -> usize {
        let HandlerEvent::Message { rpc, .. } = event else {
            return 0;
        };

        let ids = rpc.control_msgs.iter().filter_map(|msg| match msg {
            ControlAction::IDontWant(IDontWant { message_ids }) => Some(message_ids.iter()),
            _ => None,
        });

        let removed = self.message_queue.remove_data_messages(ids.flatten());
        #[cfg(feature = "metrics")]
        if let Some(counter) = self.removed_queued_messages.as_ref() {
            counter.inc_by(removed as u64);
        }
        removed
    }

    fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<
        ConnectionHandlerEvent<
            <Handler as ConnectionHandler>::OutboundProtocol,
            (),
            <Handler as ConnectionHandler>::ToBehaviour,
        >,
    > {
        if !self.peer_kind_sent
            && let Some(peer_kind) = self.peer_kind.as_ref()
        {
            self.peer_kind_sent = true;
            return Poll::Ready(ConnectionHandlerEvent::NotifyBehaviour(
                HandlerEvent::PeerKind(*peer_kind),
            ));
        }

        // process outbound stream
        loop {
            // The remote never writes on this stream. If there is anything to read, the remote
            // has closed or reset its side, or it is misbehaving. Either way it no longer reads
            // what we write here, and a write would not always fail: a muxer may accept data for
            // a stream that the remote closed and dropped.
            if let Some(substream) = self
                .outbound_substream
                .as_mut()
                .and_then(OutboundSubstreamState::substream_mut)
                && let Poll::Ready(read) = substream.poll_next_unpin(cx)
            {
                match read {
                    None => {
                        tracing::debug!(peer=%self.peer_id, "Outbound stream closed by remote")
                    }
                    Some(Err(error)) => {
                        tracing::debug!(peer=%self.peer_id, "Outbound stream failed: {error}")
                    }
                    Some(Ok(_)) => {
                        tracing::debug!(peer=%self.peer_id, "Remote wrote on our outbound stream")
                    }
                }
                self.on_outbound_substream_lost();
                break;
            }

            match self
                .outbound_substream
                .replace(OutboundSubstreamState::Poisoned)
            {
                // outbound idle state
                Some(OutboundSubstreamState::WaitingOutput(substream)) => {
                    if let Poll::Ready(mut message) = Pin::new(&mut self.message_queue).poll_pop(cx)
                    {
                        tracing::debug!(peer=%self.peer_id, ?message, "Sending gossipsub message");
                        if let RpcOut::Publish {
                            ref mut timeout, ..
                        } = message
                            && Pin::new(timeout).poll(cx).is_ready()
                        {
                            // Inform the behaviour and end the poll.
                            self.outbound_substream =
                                Some(OutboundSubstreamState::WaitingOutput(substream));
                            return Poll::Ready(ConnectionHandlerEvent::NotifyBehaviour(
                                HandlerEvent::MessageDropped(message),
                            ));
                        }
                        self.outbound_substream = Some(OutboundSubstreamState::PendingSend(
                            substream,
                            Box::new(message.into_protobuf()),
                        ));
                        continue;
                    }

                    self.outbound_substream =
                        Some(OutboundSubstreamState::WaitingOutput(substream));
                    break;
                }
                Some(OutboundSubstreamState::PendingSend(mut substream, message)) => {
                    match Sink::poll_ready(Pin::new(&mut substream), cx) {
                        Poll::Ready(Ok(())) => {
                            match Sink::start_send(Pin::new(&mut substream), *message) {
                                Ok(()) => {
                                    self.outbound_substream =
                                        Some(OutboundSubstreamState::PendingFlush(substream))
                                }
                                Err(e) => {
                                    tracing::debug!(
                                        "Failed to send message on outbound stream: {e}"
                                    );
                                    self.on_outbound_substream_lost();
                                    break;
                                }
                            }
                        }
                        Poll::Ready(Err(e)) => {
                            tracing::debug!("Failed to send message on outbound stream: {e}");
                            self.on_outbound_substream_lost();
                            break;
                        }
                        Poll::Pending => {
                            self.outbound_substream =
                                Some(OutboundSubstreamState::PendingSend(substream, message));
                            break;
                        }
                    }
                }
                Some(OutboundSubstreamState::PendingFlush(mut substream)) => {
                    match Sink::poll_flush(Pin::new(&mut substream), cx) {
                        Poll::Ready(Ok(())) => {
                            self.last_io_activity = Instant::now();
                            self.outbound_substream =
                                Some(OutboundSubstreamState::WaitingOutput(substream))
                        }
                        Poll::Ready(Err(e)) => {
                            tracing::debug!("Failed to flush outbound stream: {e}");
                            self.on_outbound_substream_lost();
                            break;
                        }
                        Poll::Pending => {
                            self.outbound_substream =
                                Some(OutboundSubstreamState::PendingFlush(substream));
                            break;
                        }
                    }
                }
                None => {
                    self.outbound_substream = None;
                    break;
                }
                Some(OutboundSubstreamState::Poisoned) => {
                    unreachable!("Error occurred during outbound stream processing")
                }
            }
        }

        // Determine if we need to create the outbound stream. This comes after the processing
        // above, so that a stream which has just failed is taken into account in this poll.
        if self.poll_outbound_substream_wanted(cx) {
            self.outbound_substream_establishing = true;
            return Poll::Ready(ConnectionHandlerEvent::OutboundSubstreamRequest {
                protocol: SubstreamProtocol::new(self.listen_protocol.clone(), ()),
            });
        }

        // Handle inbound messages.
        loop {
            match self
                .inbound_substream
                .replace(InboundSubstreamState::Poisoned)
            {
                // inbound idle state
                Some(InboundSubstreamState::WaitingInput(mut substream)) => {
                    match substream.poll_next_unpin(cx) {
                        Poll::Ready(Some(Ok(message))) => {
                            self.last_io_activity = Instant::now();
                            self.inbound_substream =
                                Some(InboundSubstreamState::WaitingInput(substream));
                            self.purge_received_idontwants(&message);
                            return Poll::Ready(ConnectionHandlerEvent::NotifyBehaviour(message));
                        }
                        Poll::Ready(Some(Err(error))) => {
                            tracing::debug!(
                                peer=%self.peer_id,
                                "Failed to read from inbound stream: {error}"
                            );
                            // Drop the stream without closing it, which resets it. The peer then
                            // sees its stream fail, and if it is still around it will
                            // re-establish its outbound stream i.e. our inbound stream. Closing
                            // our side instead would tell the peer nothing unless it reads from
                            // the stream it writes on.
                            drop(substream);
                            self.inbound_substream = None;
                            break;
                        }
                        // peer closed the stream
                        Poll::Ready(None) => {
                            tracing::debug!(peer=%self.peer_id, "Inbound stream closed by remote");
                            self.inbound_substream =
                                Some(InboundSubstreamState::Closing(substream));
                        }
                        Poll::Pending => {
                            self.inbound_substream =
                                Some(InboundSubstreamState::WaitingInput(substream));
                            break;
                        }
                    }
                }
                Some(InboundSubstreamState::Closing(mut substream)) => {
                    match Sink::poll_close(Pin::new(&mut substream), cx) {
                        Poll::Ready(res) => {
                            if let Err(e) = res {
                                // Don't close the connection but just drop the inbound substream.
                                // In case the remote has more to send, they will open up a new
                                // substream.
                                tracing::debug!("Inbound substream error while closing: {e}");
                            }
                            self.inbound_substream = None;
                            break;
                        }
                        Poll::Pending => {
                            self.inbound_substream =
                                Some(InboundSubstreamState::Closing(substream));
                            break;
                        }
                    }
                }
                None => {
                    self.inbound_substream = None;
                    break;
                }
                Some(InboundSubstreamState::Poisoned) => {
                    unreachable!("Error occurred during inbound stream processing")
                }
            }
        }

        Poll::Pending
    }
}

impl ConnectionHandler for Handler {
    type FromBehaviour = HandlerIn;
    type ToBehaviour = HandlerEvent;
    type InboundOpenInfo = ();
    type InboundProtocol = either::Either<ProtocolConfig, DeniedUpgrade>;
    type OutboundOpenInfo = ();
    type OutboundProtocol = ProtocolConfig;

    fn listen_protocol(&self) -> SubstreamProtocol<Self::InboundProtocol> {
        match self {
            Handler::Enabled(handler) => {
                SubstreamProtocol::new(either::Either::Left(handler.listen_protocol.clone()), ())
            }
            Handler::Disabled(_) => {
                SubstreamProtocol::new(either::Either::Right(DeniedUpgrade), ())
            }
        }
    }

    fn on_behaviour_event(&mut self, message: HandlerIn) {
        match self {
            Handler::Enabled(handler) => match message {
                HandlerIn::JoinedMesh => {
                    handler.in_mesh = true;
                }
                HandlerIn::LeftMesh => {
                    handler.in_mesh = false;
                }
            },
            Handler::Disabled(_) => {
                tracing::debug!(?message, "Handler is disabled. Dropping message");
            }
        }
    }

    fn connection_keep_alive(&self) -> bool {
        matches!(self, Handler::Enabled(h) if h.in_mesh)
    }

    #[tracing::instrument(level = "trace", name = "ConnectionHandler::poll", skip(self, cx))]
    fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<ConnectionHandlerEvent<Self::OutboundProtocol, (), Self::ToBehaviour>> {
        match self {
            Handler::Enabled(handler) => handler.poll(cx),
            Handler::Disabled(DisabledHandler::ProtocolUnsupported { peer_kind_sent }) => {
                if !*peer_kind_sent {
                    *peer_kind_sent = true;
                    return Poll::Ready(ConnectionHandlerEvent::NotifyBehaviour(
                        HandlerEvent::PeerKind(PeerKind::NotSupported),
                    ));
                }

                Poll::Pending
            }
            Handler::Disabled(DisabledHandler::MaxSubstreamAttempts) => Poll::Pending,
        }
    }

    fn on_connection_event(
        &mut self,
        event: ConnectionEvent<Self::InboundProtocol, Self::OutboundProtocol>,
    ) {
        match self {
            Handler::Enabled(handler) => {
                let now = Instant::now();

                if event.is_inbound()
                    && handler.inbound_substream_attempts.record(now) >= MAX_SUBSTREAM_ATTEMPTS
                {
                    tracing::warn!(
                        peer=%handler.peer_id,
                        "The maximum number of inbound substreams attempts has been exceeded"
                    );
                    *self = Handler::Disabled(DisabledHandler::MaxSubstreamAttempts);
                    return;
                }

                if event.is_outbound() {
                    handler.outbound_substream_establishing = false;

                    if handler.outbound_substream_attempts.record(now) >= MAX_SUBSTREAM_ATTEMPTS {
                        tracing::warn!(
                            peer=%handler.peer_id,
                            "The maximum number of outbound substream attempts has been exceeded"
                        );
                        *self = Handler::Disabled(DisabledHandler::MaxSubstreamAttempts);
                        return;
                    }
                }

                match event {
                    ConnectionEvent::FullyNegotiatedInbound(FullyNegotiatedInbound {
                        protocol,
                        ..
                    }) => match protocol {
                        Either::Left(protocol) => handler.on_fully_negotiated_inbound(protocol),
                        Either::Right(v) => match v {},
                    },
                    ConnectionEvent::FullyNegotiatedOutbound(fully_negotiated_outbound) => {
                        handler.on_fully_negotiated_outbound(fully_negotiated_outbound)
                    }
                    ConnectionEvent::DialUpgradeError(DialUpgradeError {
                        error: StreamUpgradeError::Timeout,
                        ..
                    }) => {
                        tracing::debug!("Dial upgrade error: Protocol negotiation timeout");
                        handler.retry_outbound_substream_later();
                    }
                    ConnectionEvent::DialUpgradeError(DialUpgradeError {
                        error: StreamUpgradeError::Apply(e),
                        ..
                    }) => match e {},
                    ConnectionEvent::DialUpgradeError(DialUpgradeError {
                        error: StreamUpgradeError::NegotiationFailed,
                        ..
                    }) => {
                        // The protocol is not supported
                        tracing::debug!(
                            "The remote peer does not support gossipsub on this connection"
                        );
                        *self = Handler::Disabled(DisabledHandler::ProtocolUnsupported {
                            peer_kind_sent: false,
                        });
                    }
                    ConnectionEvent::DialUpgradeError(DialUpgradeError {
                        error: StreamUpgradeError::Io(e),
                        ..
                    }) => {
                        tracing::debug!("Protocol negotiation failed: {e}");
                        handler.retry_outbound_substream_later();
                    }
                    _ => {}
                }
            }
            Handler::Disabled(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use futures::{future::poll_fn, task::noop_waker_ref};
    use libp2p_swarm::handler::ListenUpgradeError;

    use super::*;
    use crate::topic::TopicHash;

    /// The tests that need real substreams are in `behaviour/tests/stream_lifecycle.rs`.
    fn handler(queue: &Queue) -> Handler {
        Handler::new(
            PeerId::random(),
            ProtocolConfig::default(),
            queue.clone(),
            #[cfg(feature = "metrics")]
            None,
        )
    }

    /// Attempts count against the limit only for the length of the window.
    #[test]
    fn substream_attempts_older_than_the_window_are_forgotten() {
        let start = Instant::now();
        let mut attempts = SubstreamAttempts::default();

        for attempt in 1..MAX_SUBSTREAM_ATTEMPTS {
            assert_eq!(attempts.record(start), attempt);
        }

        // One more attempt now would reach the limit. After the window it is the only one.
        let later = start + SUBSTREAM_ATTEMPTS_WINDOW + Duration::from_secs(1);
        assert_eq!(attempts.record(later), 1);

        // An attempt that is exactly one window old still counts.
        assert_eq!(attempts.record(later + SUBSTREAM_ATTEMPTS_WINDOW), 2);
    }

    /// An outbound upgrade that times out counts as an attempt, although no substream ever
    /// existed. The handler tries again by itself, after a wait that doubles each time, and the
    /// fifth attempt within the window disables it.
    ///
    /// CURRENT: the disabled handler emits no event, leaves queued RPCs in the queue, refuses
    /// inbound streams and stops asking for the connection to be kept alive.
    #[tokio::test]
    async fn failed_outbound_upgrades_are_retried_with_backoff_until_the_handler_is_disabled() {
        let mut queue = Queue::new(16);
        let mut handler = handler(&queue);
        queue
            .try_push(RpcOut::Subscribe {
                topic: TopicHash::from_raw("t"),
                requests_partial: false,
                supports_partial: false,
            })
            .unwrap();
        handler.on_behaviour_event(HandlerIn::JoinedMesh);
        assert!(handler.connection_keep_alive());

        let mut waits = Vec::new();
        for attempt in 1..=MAX_SUBSTREAM_ATTEMPTS {
            // An RPC is queued and there is no outbound substream, so the handler asks for one.
            // Nothing but its own timer wakes it for that.
            let failed = Instant::now();
            let event = poll_fn(|cx| handler.poll(cx)).await;
            waits.push(failed.elapsed());
            assert!(matches!(
                event,
                ConnectionHandlerEvent::OutboundSubstreamRequest { .. }
            ));

            handler.on_connection_event(ConnectionEvent::DialUpgradeError(DialUpgradeError {
                info: (),
                error: StreamUpgradeError::Timeout,
            }));

            let disabled = matches!(
                handler,
                Handler::Disabled(DisabledHandler::MaxSubstreamAttempts)
            );
            assert_eq!(disabled, attempt == MAX_SUBSTREAM_ATTEMPTS, "{attempt}");
        }

        // The first request is not delayed. The ones after it wait 100, 200, 400 and 800 ms.
        // The timer may fire a little early, so allow for a tenth less.
        assert!(waits[0] < OUTBOUND_RETRY_DELAY / 2, "{waits:?}");
        for (failures, wait) in waits.iter().enumerate().skip(1) {
            let expected = OUTBOUND_RETRY_DELAY * 2u32.pow(failures as u32 - 1);
            assert!(*wait >= expected.mul_f32(0.9), "{waits:?}");
        }

        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(handler.poll(&mut cx).is_pending());
        assert!(!queue.is_empty());
        assert!(matches!(
            handler.listen_protocol().upgrade(),
            either::Either::Right(DeniedUpgrade)
        ));
        assert!(!handler.connection_keep_alive());
    }

    /// The inbound upgrade cannot fail, so `ListenUpgradeError` cannot be built for this handler:
    /// its error has no values. The inbound count is therefore the number of inbound substreams
    /// that were negotiated. Checked by the compiler, never called.
    #[allow(dead_code)]
    fn listen_upgrade_error_has_no_values(
        error: ListenUpgradeError<(), <Handler as ConnectionHandler>::InboundProtocol>,
    ) -> Infallible {
        match error.error {
            either::Either::Left(never) => never,
            either::Either::Right(never) => never,
        }
    }
}
