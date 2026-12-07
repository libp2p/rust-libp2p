// Copyright 2017-2020 Parity Technologies (UK) Ltd.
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
    collections::{
        HashMap, HashSet,
        hash_map::{DefaultHasher, Entry},
    },
    fmt,
    hash::{Hash, Hasher},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    num::NonZeroU32,
    pin::Pin,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use futures::{
    channel::oneshot,
    future::{BoxFuture, Either},
    prelude::*,
    ready,
    stream::{SelectAll, StreamExt},
};
use hashlink::LruCache;
use if_watch::IfEvent;
use libp2p_core::{
    Endpoint, Transport,
    multiaddr::{Multiaddr, Protocol},
    transport::{DialOpts, ListenerId, PortUse, TransportError, TransportEvent},
};
use libp2p_identity::PeerId;
use socket2::{Domain, Socket, Type};

use crate::{
    ConnectError, Connecting, Connection, Error, Incoming,
    config::{Config, InboundAddressValidation, QuinnConfig},
    hole_punching::hole_puncher,
    provider::Provider,
};

/// Implementation of the [`Transport`] trait for QUIC.
///
/// By default only QUIC Version 1 (RFC 9000) is supported. In the [`Multiaddr`] this maps to
/// [`libp2p_core::multiaddr::Protocol::QuicV1`].
/// The [`libp2p_core::multiaddr::Protocol::Quic`] codepoint is interpreted as QUIC version
/// draft-29 and only supported if [`Config::support_draft_29`] is set to `true`.
/// Note that in that case servers support both version an all QUIC listening addresses.
///
/// Version draft-29 should only be used to connect to nodes from other libp2p implementations
/// that do not support `QuicV1` yet. Support for it will be removed long-term.
/// See <https://github.com/multiformats/multiaddr/issues/145>.
#[derive(Debug)]
pub struct GenTransport<P: Provider> {
    /// Config for the inner [`quinn`] structs.
    quinn_config: QuinnConfig,
    /// Timeout for the [`Connecting`] future.
    handshake_timeout: Duration,
    /// When to send a Retry packet to inbound connections
    /// with an unvalidated source address.
    inbound_address_validation: InboundAddressValidation,
    /// Whether draft-29 is supported for dialing and listening.
    support_draft_29: bool,
    /// Streams of active [`Listener`]s.
    listeners: SelectAll<Listener<P>>,
    /// Dialer for each socket family if no matching listener exists.
    dialer: HashMap<SocketFamily, quinn::Endpoint>,
    /// Waker to poll the transport again when a new dialer or listener is added.
    waker: Option<Waker>,
    /// Holepunching attempts
    hole_punch_attempts: HashMap<SocketAddr, oneshot::Sender<Incoming>>,
}

#[expect(deprecated)]
impl<P: Provider> GenTransport<P> {
    /// Create a new [`GenTransport`] with the given [`Config`].
    pub fn new(config: Config) -> Self {
        let handshake_timeout = config.handshake_timeout;
        let inbound_address_validation = config.inbound_address_validation;
        let support_draft_29 = config.support_draft_29;
        let quinn_config = config.into();
        Self {
            listeners: SelectAll::new(),
            quinn_config,
            handshake_timeout,
            inbound_address_validation,
            dialer: HashMap::new(),
            waker: None,
            support_draft_29,
            hole_punch_attempts: Default::default(),
        }
    }

    /// Create a new [`quinn::Endpoint`] with the given configs.
    fn new_endpoint(
        endpoint_config: quinn::EndpointConfig,
        server_config: Option<quinn::ServerConfig>,
        socket: UdpSocket,
    ) -> Result<quinn::Endpoint, Error> {
        use crate::provider::Runtime;
        match P::runtime() {
            #[cfg(feature = "tokio")]
            Runtime::Tokio => {
                let runtime = std::sync::Arc::new(quinn::TokioRuntime);
                let endpoint =
                    quinn::Endpoint::new(endpoint_config, server_config, socket, runtime)?;
                Ok(endpoint)
            }
            Runtime::Dummy => {
                let _ = endpoint_config;
                let _ = server_config;
                let _ = socket;
                let err = std::io::Error::other("no async runtime found");
                Err(Error::Io(err))
            }
        }
    }

    /// Extract the addr, quic version and peer id from the given [`Multiaddr`].
    fn remote_multiaddr_to_socketaddr(
        &self,
        addr: Multiaddr,
        check_unspecified_addr: bool,
    ) -> Result<
        (SocketAddr, ProtocolVersion, Option<PeerId>),
        TransportError<<Self as Transport>::Error>,
    > {
        let (socket_addr, version, peer_id) = multiaddr_to_socketaddr(&addr, self.support_draft_29)
            .ok_or_else(|| TransportError::MultiaddrNotSupported(addr.clone()))?;
        if check_unspecified_addr && (socket_addr.port() == 0 || socket_addr.ip().is_unspecified())
        {
            return Err(TransportError::MultiaddrNotSupported(addr));
        }
        Ok((socket_addr, version, peer_id))
    }

    /// Pick any listener to use for dialing.
    fn eligible_listener(&mut self, socket_addr: &SocketAddr) -> Option<&mut Listener<P>> {
        let mut listeners: Vec<_> = self
            .listeners
            .iter_mut()
            .filter(|l| {
                if l.is_closed {
                    return false;
                }
                SocketFamily::is_same(&l.socket_addr().ip(), &socket_addr.ip())
            })
            .filter(|l| {
                if socket_addr.ip().is_loopback() {
                    l.listening_addresses
                        .iter()
                        .any(|ip_addr| ip_addr.is_loopback())
                } else {
                    true
                }
            })
            .collect();
        match listeners.len() {
            0 => None,
            1 => listeners.pop(),
            _ => {
                // Pick any listener to use for dialing.
                // We hash the socket address to achieve determinism.
                let mut hasher = DefaultHasher::new();
                socket_addr.hash(&mut hasher);
                let index = hasher.finish() as usize % listeners.len();
                Some(listeners.swap_remove(index))
            }
        }
    }

    fn create_socket(&self, socket_addr: SocketAddr) -> io::Result<UdpSocket> {
        let socket = Socket::new(
            Domain::for_address(socket_addr),
            Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        if socket_addr.is_ipv6() {
            socket.set_only_v6(true)?;
        }

        socket.bind(&socket_addr.into())?;

        Ok(socket.into())
    }

    fn bound_socket(&mut self, socket_addr: SocketAddr) -> Result<quinn::Endpoint, Error> {
        let socket_family = socket_addr.ip().into();
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
        let listen_socket_addr = match socket_family {
            SocketFamily::Ipv4 => SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0),
            SocketFamily::Ipv6 => SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0),
        };
        let socket = UdpSocket::bind(listen_socket_addr)?;
        let endpoint_config = self.quinn_config.endpoint_config.clone();
        let endpoint = Self::new_endpoint(endpoint_config, None, socket)?;
        Ok(endpoint)
    }
}

impl<P: Provider> Transport for GenTransport<P> {
    type Output = (PeerId, Connection);
    type Error = Error;
    type ListenerUpgrade = Incoming;
    type Dial = BoxFuture<'static, Result<Self::Output, Self::Error>>;

    fn listen_on(
        &mut self,
        listener_id: ListenerId,
        addr: Multiaddr,
    ) -> Result<(), TransportError<Self::Error>> {
        let (socket_addr, version, _peer_id) = self.remote_multiaddr_to_socketaddr(addr, false)?;
        let endpoint_config = self.quinn_config.endpoint_config.clone();
        let server_config = self.quinn_config.server_config.clone();
        let socket = self.create_socket(socket_addr).map_err(Self::Error::from)?;

        let socket_c = socket.try_clone().map_err(Self::Error::from)?;
        let endpoint = Self::new_endpoint(endpoint_config, Some(server_config), socket)?;
        let listener = Listener::new(
            listener_id,
            socket_c,
            endpoint,
            self.handshake_timeout,
            self.inbound_address_validation,
            version,
        )?;
        self.listeners.push(listener);

        if let Some(waker) = self.waker.take() {
            waker.wake();
        }

        // Remove dialer endpoint so that the endpoint is dropped once the last
        // connection that uses it is closed.
        // New outbound connections will use the bidirectional (listener) endpoint.
        self.dialer.remove(&socket_addr.ip().into());

        Ok(())
    }

    fn remove_listener(&mut self, id: ListenerId) -> bool {
        if let Some(listener) = self.listeners.iter_mut().find(|l| l.listener_id == id) {
            // Close the listener, which will eventually finish its stream.
            // `SelectAll` removes streams once they are finished.
            listener.close(Ok(()));
            true
        } else {
            false
        }
    }

    fn dial(
        &mut self,
        addr: Multiaddr,
        dial_opts: DialOpts,
    ) -> Result<Self::Dial, TransportError<Self::Error>> {
        let (socket_addr, version, peer_id) =
            self.remote_multiaddr_to_socketaddr(addr.clone(), true)?;

        match (dial_opts.role, dial_opts.port_use) {
            (Endpoint::Dialer, _) | (Endpoint::Listener, PortUse::Reuse) => {
                let endpoint = if let Some(listener) = dial_opts
                    .port_use
                    .eq(&PortUse::Reuse)
                    .then(|| self.eligible_listener(&socket_addr))
                    .flatten()
                {
                    listener.endpoint.clone()
                } else {
                    let socket_family = socket_addr.ip().into();

                    if dial_opts.port_use == PortUse::Reuse {
                        if let Some(occupied) = self.dialer.get(&socket_family) {
                            occupied.clone()
                        } else {
                            let endpoint = self.bound_socket(socket_addr)?;
                            self.dialer.insert(socket_family, endpoint.clone());
                            endpoint
                        }
                    } else {
                        self.bound_socket(socket_addr)?
                    }
                };
                let handshake_timeout = self.handshake_timeout;
                let mut client_config = self.quinn_config.client_config.clone();
                if version == ProtocolVersion::Draft29 {
                    client_config.version(0xff00_001d);
                }
                Ok(Box::pin(async move {
                    // This `"l"` seems necessary because an empty string is an invalid domain
                    // name. While we don't use domain names, the underlying rustls library
                    // is based upon the assumption that we do.
                    let connecting = endpoint
                        .connect_with(client_config, socket_addr, "l")
                        .map_err(ConnectError)?;
                    Connecting::new(connecting, handshake_timeout).await
                }))
            }
            (Endpoint::Listener, _) => {
                let peer_id = peer_id.ok_or(TransportError::MultiaddrNotSupported(addr.clone()))?;

                let socket = self
                    .eligible_listener(&socket_addr)
                    .ok_or(TransportError::Other(
                        Error::NoActiveListenerForDialAsListener,
                    ))?
                    .try_clone_socket()
                    .map_err(Self::Error::from)?;

                tracing::debug!("Preparing for hole-punch from {addr}");

                let hole_puncher = hole_puncher::<P>(socket, socket_addr, self.handshake_timeout);

                let (sender, receiver) = oneshot::channel();

                match self.hole_punch_attempts.entry(socket_addr) {
                    Entry::Occupied(mut sender_entry) => {
                        // Stale senders, i.e. from failed hole punches are not removed.
                        // Thus, we can just overwrite a stale sender.
                        if !sender_entry.get().is_canceled() {
                            return Err(TransportError::Other(Error::HolePunchInProgress(
                                socket_addr,
                            )));
                        }
                        sender_entry.insert(sender);
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(sender);
                    }
                };

                Ok(Box::pin(async move {
                    futures::pin_mut!(hole_puncher);
                    match futures::future::select(receiver, hole_puncher).await {
                        Either::Left((message, _)) => {
                            let (inbound_peer_id, connection) = message
                                .expect(
                                    "hole punch connection sender is never dropped before receiver",
                                )
                                .await?;
                            if inbound_peer_id != peer_id {
                                tracing::warn!(
                                    peer=%peer_id,
                                    inbound_peer=%inbound_peer_id,
                                    socket_address=%socket_addr,
                                    "expected inbound connection from socket_address to resolve to peer but got inbound peer"
                                );
                            }
                            Ok((inbound_peer_id, connection))
                        }
                        Either::Right((hole_punch_err, _)) => Err(hole_punch_err),
                    }
                }))
            }
        }
    }

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<TransportEvent<Self::ListenerUpgrade, Self::Error>> {
        while let Poll::Ready(Some(ev)) = self.listeners.poll_next_unpin(cx) {
            match ev {
                TransportEvent::Incoming {
                    listener_id,
                    mut upgrade,
                    local_addr,
                    send_back_addr,
                } => {
                    let socket_addr =
                        multiaddr_to_socketaddr(&send_back_addr, self.support_draft_29)
                            .unwrap()
                            .0;

                    if let Some(sender) = self.hole_punch_attempts.remove(&socket_addr) {
                        match sender.send(upgrade) {
                            Ok(()) => continue,
                            Err(timed_out_holepunch) => {
                                upgrade = timed_out_holepunch;
                            }
                        }
                    }

                    return Poll::Ready(TransportEvent::Incoming {
                        listener_id,
                        upgrade,
                        local_addr,
                        send_back_addr,
                    });
                }
                _ => return Poll::Ready(ev),
            }
        }

        self.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl From<Error> for TransportError<Error> {
    fn from(err: Error) -> Self {
        TransportError::Other(err)
    }
}

/// Decides whether an inbound connection attempt with an unvalidated source
/// address must pass a QUIC Retry round trip before the handshake is started.
#[derive(Debug)]
struct InboundRetryLimiter {
    /// When to validate unvalidated addresses at all.
    validation: InboundAddressValidation,
    /// Budgets of the source addresses seen so far, see [`Self::bucket_key`].
    buckets: LruCache<IpAddr, TokenBucket>,
    /// Budget shared by all source addresses, so that an attacker spoofing
    /// source addresses does not get a fresh [`Self::buckets`] budget per
    /// address.
    ///
    /// [`None`] unless validation is [`InboundAddressValidation::RateLimited`].
    global: Option<TokenBucket>,
}

/// Maximum number of remembered source addresses, 4096 ≈ 400 KB.
const MAX_BUCKETS: usize = 4096;

/// Budget of unvalidated connection attempts, either of a single source
/// address or of all of them together.
#[derive(Debug, Clone, Copy)]
struct TokenBucket {
    capacity: f64,
    refill_per_second: f64,
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(capacity: NonZeroU32, refill_per_second: f64) -> Self {
        let capacity = f64::from(capacity.get());
        Self {
            capacity,
            refill_per_second,
            tokens: capacity,
            last_refill: Instant::now(),
        }
    }
    fn refill(&mut self) {
        let now = Instant::now();
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.last_refill = now;
        // Add the tokens accrued while idle, but never hold more than the burst capacity.
        self.tokens = (self.tokens + elapsed * self.refill_per_second).min(self.capacity);
    }
}

impl InboundRetryLimiter {
    fn new(validation: InboundAddressValidation) -> Self {
        let global = match validation {
            InboundAddressValidation::RateLimited { global, .. } => {
                Some(TokenBucket::new(global.burst, global.refill_per_second))
            }
            InboundAddressValidation::Disabled | InboundAddressValidation::Always => None,
        };
        Self {
            validation,
            buckets: LruCache::new(MAX_BUCKETS),
            global,
        }
    }

    /// Whether an inbound connection attempt from `remote` with an unvalidated
    /// address may proceed without a Retry packet, consuming a token if so.
    ///
    /// Attempts with an already validated address never consult the limiter.
    fn allow_without_retry(&mut self, remote: IpAddr) -> bool {
        // Unwrap IPv4-mapped IPv6 addresses, as received on dual-stack
        // listeners, so they key and check as plain IPv4 addresses.
        let remote = remote.to_canonical();

        let InboundAddressValidation::RateLimited { per_source, .. } = self.validation else {
            return matches!(self.validation, InboundAddressValidation::Disabled);
        };

        // Local connections are always allowed.
        if remote.is_loopback() {
            return true;
        }

        let key = Self::bucket_key(remote);

        let bucket = self.buckets.entry(key).or_insert(TokenBucket::new(
            per_source.burst,
            per_source.refill_per_second,
        ));

        bucket.refill();
        if bucket.tokens < 1.0 {
            return false;
        }
        bucket.tokens -= 1.0;

        // The shared budget is checked after the per-source one, so that
        // attempts rejected by their own source never consume it.
        // go-libp2p's `rate.Limiter.Allow` follows the same order of checks,
        // but cannot hand a token back once taken; owning the buckets here, we
        // refund the source's token instead of draining its budget for a
        // rejection it did not cause.
        let global = self
            .global
            .as_mut()
            .expect("the global budget is set for `RateLimited`");
        global.refill();
        if global.tokens < 1.0 {
            bucket.tokens += 1.0;
            return false;
        }
        global.tokens -= 1.0;

        true
    }

    /// IPv4 addresses are keyed exactly, IPv6 addresses by their /58 prefix,
    /// so rotating within a prefix does not yield a fresh budget.
    fn bucket_key(ip: IpAddr) -> IpAddr {
        let IpAddr::V6(v6) = ip else {
            return ip;
        };
        let mut octets = v6.octets();
        let mut prefix = [0u8; 8];
        prefix.copy_from_slice(&octets[..8]);
        // Keep the first 58 bits, i.e. mask off the remaining 6 bits of the /64.
        let prefix = u64::from_be_bytes(prefix) & !0x3f;
        octets[..8].copy_from_slice(&prefix.to_be_bytes());
        IpAddr::V6(Ipv6Addr::from(octets))
    }
}

#[cfg(test)]
mod retry_limiter_tests {
    use std::num::NonZeroU32;

    use super::*;
    use crate::RateLimit;

    const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4));
    const OTHER_PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(5, 6, 7, 8));

    fn rate_limit(burst: u32, refill_per_second: f64) -> RateLimit {
        RateLimit {
            burst: NonZeroU32::new(burst).expect("burst must be non-zero"),
            refill_per_second,
        }
    }

    /// A per-source budget of `burst`/`refill_per_second` paired with a global
    /// budget large enough never to bind, so that the test only exercises the
    /// per-source limits.
    fn rate_limited(burst: u32, refill_per_second: f64) -> InboundAddressValidation {
        InboundAddressValidation::RateLimited {
            per_source: rate_limit(burst, refill_per_second),
            global: rate_limit(1_000_000, 1_000.0),
        }
    }

    /// Both budgets explicitly, `(per_source, global)`, each as
    /// `(burst, refill_per_second)`.
    fn rate_limited_globally(
        per_source: (u32, f64),
        global: (u32, f64),
    ) -> InboundAddressValidation {
        InboundAddressValidation::RateLimited {
            per_source: rate_limit(per_source.0, per_source.1),
            global: rate_limit(global.0, global.1),
        }
    }

    #[test]
    fn disabled_never_validates() {
        let mut limiter = InboundRetryLimiter::new(InboundAddressValidation::Disabled);

        for _ in 0..1000 {
            assert!(limiter.allow_without_retry(PEER));
        }
    }

    #[test]
    fn always_validates() {
        let mut limiter = InboundRetryLimiter::new(InboundAddressValidation::Always);

        for _ in 0..1000 {
            assert!(!limiter.allow_without_retry(PEER));
        }
    }

    #[test]
    fn rate_limited_is_per_source_address() {
        let mut limiter = InboundRetryLimiter::new(rate_limited(4, 0.1));

        for _ in 0..4 {
            assert!(limiter.allow_without_retry(PEER));
        }

        // Drained: this source must pass address validation ...
        assert!(!limiter.allow_without_retry(PEER));
        assert!(!limiter.allow_without_retry(PEER));

        // ... while other sources keep their own budget.
        for _ in 0..4 {
            assert!(limiter.allow_without_retry(OTHER_PEER));
        }
        assert!(!limiter.allow_without_retry(OTHER_PEER));
    }

    /// Pretends the budget of `ip` was drained `elapsed` ago, so that the next
    /// call to [`InboundRetryLimiter::allow_without_retry`] refills it as if that
    /// much time had passed.
    fn backdate(limiter: &mut InboundRetryLimiter, ip: IpAddr, elapsed: Duration) {
        let key = InboundRetryLimiter::bucket_key(ip.to_canonical());
        let bucket = limiter
            .buckets
            .get_mut(&key)
            .expect("budget must exist for this source");
        bucket.tokens = 0.0;
        bucket.last_refill = Instant::now()
            .checked_sub(elapsed)
            .expect("monotonic clock must have started before the simulated idle period");
    }

    /// Pretends the shared budget was drained `elapsed` ago, so that the next
    /// call to [`InboundRetryLimiter::allow_without_retry`] refills it as if
    /// that much time had passed.
    fn backdate_global(limiter: &mut InboundRetryLimiter, elapsed: Duration) {
        let bucket = limiter.global.as_mut().expect("global budget must exist");
        bucket.tokens = 0.0;
        bucket.last_refill = Instant::now()
            .checked_sub(elapsed)
            .expect("monotonic clock must have started before the simulated idle period");
    }

    #[test]
    fn rate_limited_refills_over_time_without_exceeding_burst() {
        let mut limiter = InboundRetryLimiter::new(rate_limited(4, 0.1));
        for _ in 0..4 {
            assert!(limiter.allow_without_retry(PEER));
        }
        assert!(!limiter.allow_without_retry(PEER));

        // 0.1 tokens per second, i.e. one token every 10 seconds.
        backdate(&mut limiter, PEER, Duration::from_secs(11));
        assert!(limiter.allow_without_retry(PEER));

        // No matter how long the source idles, never more than the burst of 4
        // accumulates: 60 seconds of idling would accrue 6 tokens.
        backdate(&mut limiter, PEER, Duration::from_secs(60));
        for _ in 0..4 {
            assert!(limiter.allow_without_retry(PEER));
        }
        assert!(!limiter.allow_without_retry(PEER));
    }

    #[test]
    fn global_budget_caps_all_sources_combined() {
        // Every source gets a fresh per-source budget, exactly as an attacker
        // spoofing source addresses would, but the shared budget caps all of
        // them together.
        let mut limiter = InboundRetryLimiter::new(rate_limited_globally((4, 0.1), (6, 0.1)));

        let sources: Vec<IpAddr> = (0..20)
            .map(|i| IpAddr::V4(Ipv4Addr::new(10, 0, 0, i + 1)))
            .collect();

        // The first `global.burst` attempts pass, ...
        for source in sources.iter().take(6) {
            assert!(limiter.allow_without_retry(*source));
        }
        // ... and every further attempt is sent to a Retry round trip, whatever
        // its source, even though each of those sources still has budget left
        // of its own.
        for source in &sources[6..] {
            assert!(!limiter.allow_without_retry(*source));
        }
        assert!(
            !limiter.allow_without_retry(sources[0]),
            "the shared budget applies to already-seen sources too"
        );

        let global = limiter
            .global
            .as_ref()
            .expect("rate limiting is configured with a global budget");
        assert!(
            global.tokens < 1.0,
            "the shared budget must be spent, it is {}",
            global.tokens
        );
    }

    #[test]
    fn global_budget_refills_over_time() {
        let mut limiter = InboundRetryLimiter::new(rate_limited_globally((4, 0.1), (4, 0.1)));

        for _ in 0..4 {
            assert!(limiter.allow_without_retry(PEER));
        }
        assert!(!limiter.allow_without_retry(PEER));

        // The shared budget accrues one token every 10 seconds as well, and
        // `OTHER_PEER` still has a full budget of its own, so only the shared
        // budget was keeping it in a Retry round trip.
        backdate_global(&mut limiter, Duration::from_secs(11));
        assert!(limiter.allow_without_retry(OTHER_PEER));
        assert!(!limiter.allow_without_retry(OTHER_PEER));
    }

    #[test]
    fn per_source_denial_does_not_consume_the_global_budget() {
        let mut limiter = InboundRetryLimiter::new(rate_limited_globally((2, 0.1), (4, 0.1)));

        for _ in 0..2 {
            assert!(limiter.allow_without_retry(PEER));
        }
        let global = limiter
            .global
            .as_ref()
            .expect("rate limiting is configured with a global budget");
        let spent_by_own_budget = 4.0 - global.tokens;

        // `PEER`'s own budget is spent: it must be sent to a Retry round trip,
        // and those rejected attempts must not eat into the shared budget
        // either.
        for _ in 0..10 {
            assert!(!limiter.allow_without_retry(PEER));
        }
        let global = limiter
            .global
            .as_ref()
            .expect("rate limiting is configured with a global budget");
        assert!(
            (4.0 - global.tokens - spent_by_own_budget).abs() < 1e-3,
            "rejections by the per-source budget must not consume global tokens, \
             the shared budget is at {}",
            global.tokens
        );
    }

    #[test]
    fn global_denial_refunds_the_source_budget() {
        let mut limiter = InboundRetryLimiter::new(rate_limited_globally((4, 0.1), (1, 0.1)));

        assert!(limiter.allow_without_retry(PEER));

        // The shared budget is spent, so every source is sent to a Retry round
        // trip from now on ...
        for _ in 0..10 {
            assert!(!limiter.allow_without_retry(OTHER_PEER));
        }
        // ... without the rejected attempts draining the budget of the source
        // they were rejected for.
        let other = limiter
            .buckets
            .get(&InboundRetryLimiter::bucket_key(OTHER_PEER))
            .expect("budget must exist for this source");
        assert!(
            (other.tokens - 4.0).abs() < 1e-3,
            "a rejection by the shared budget must be refunded to the source, \
             its budget is at {}",
            other.tokens
        );

        // Once the shared budget refills, the source can connect without a
        // Retry again, using the budget it never lost.
        backdate_global(&mut limiter, Duration::from_secs(11));
        assert!(limiter.allow_without_retry(OTHER_PEER));
    }

    #[test]
    fn loopback_is_exempt() {
        let mut limiter = InboundRetryLimiter::new(rate_limited(4, 0.1));

        for _ in 0..1000 {
            assert!(limiter.allow_without_retry(IpAddr::V4(Ipv4Addr::LOCALHOST)));
            assert!(limiter.allow_without_retry(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        }

        // Exempt addresses never consume or occupy a budget.
        assert!(limiter.buckets.is_empty());
        let global = limiter
            .global
            .as_ref()
            .expect("rate limiting is configured with a global budget");
        assert_eq!(
            global.tokens, global.capacity,
            "loopback attempts must not consume the global budget"
        );
    }

    #[test]
    fn ipv4_mapped_addresses_share_the_ipv4_budget() {
        let mut limiter = InboundRetryLimiter::new(rate_limited(4, 0.1));
        let mapped: IpAddr = "::ffff:1.2.3.4".parse().expect("valid address");
        let mapped_loopback: IpAddr = "::ffff:127.0.0.1".parse().expect("valid address");

        // As received on a dual-stack listener, the mapped form must share the
        // budget of the plain IPv4 address instead of keying a /58 of its own.
        for _ in 0..4 {
            assert!(limiter.allow_without_retry(PEER));
        }
        assert!(!limiter.allow_without_retry(mapped));

        // The loopback exemption applies to the mapped form as well.
        assert!(limiter.allow_without_retry(mapped_loopback));
    }

    #[test]
    fn ipv6_is_bucketed_per_58_prefix() {
        let mut limiter = InboundRetryLimiter::new(rate_limited(4, 0.1));
        let a: IpAddr = "2001:db8::1".parse().expect("valid address");
        let b: IpAddr = "2001:db8:0:3f::1".parse().expect("valid address");
        let c: IpAddr = "2001:db8:0:40::1".parse().expect("valid address");

        for _ in 0..4 {
            assert!(limiter.allow_without_retry(a));
        }

        // Rotation within the /58 must not grant a fresh budget.
        assert!(!limiter.allow_without_retry(b));

        // A different /58 has its own budget.
        for _ in 0..4 {
            assert!(limiter.allow_without_retry(c));
        }
        assert!(!limiter.allow_without_retry(c));
    }

    #[test]
    fn lru_evicts_least_recently_used() {
        let mut limiter = InboundRetryLimiter::new(rate_limited(4, 0.1));
        let first = IpAddr::V4(Ipv4Addr::from(0x0100_0000u32));
        let last = IpAddr::V4(Ipv4Addr::from(0x0100_0000u32 + (MAX_BUCKETS as u32 - 1)));

        // Fill the cache to capacity and drain every budget on the way.
        for i in 0..MAX_BUCKETS {
            let addr = IpAddr::V4(Ipv4Addr::from(0x0100_0000u32 + i as u32));
            for _ in 0..4 {
                let _ = limiter.allow_without_retry(addr);
            }
        }
        assert_eq!(limiter.buckets.len(), MAX_BUCKETS);

        // A new source is remembered, evicting the least recently used budget
        // instead of being forced through a Retry round trip.
        let newcomer = IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9));
        assert!(limiter.allow_without_retry(newcomer));
        // hashlink's `LruCache::entry` allows capacity + 1:
        // it evicts on the next access, not on insert.
        assert_eq!(limiter.buckets.len(), MAX_BUCKETS + 1);

        // The evicted source starts over with a fresh budget ...
        assert!(limiter.allow_without_retry(first));
        // ... while a recently used one keeps its drained budget.
        assert!(!limiter.allow_without_retry(last));
    }
}

/// Listener for incoming connections.
struct Listener<P: Provider> {
    /// Id of the listener.
    listener_id: ListenerId,

    /// Version of the supported quic protocol.
    version: ProtocolVersion,

    /// Endpoint
    endpoint: quinn::Endpoint,

    /// An underlying copy of the socket to be able to hole punch with
    socket: UdpSocket,

    /// A future to poll new incoming connections.
    accept: BoxFuture<'static, Option<quinn::Incoming>>,
    /// Timeout for connection establishment on inbound connections.
    handshake_timeout: Duration,

    /// Decides whether an inbound connection attempt with an unvalidated source
    /// address must pass a Retry round trip before the handshake starts.
    retry_limiter: InboundRetryLimiter,

    /// Watcher for network interface changes.
    ///
    /// None if we are only listening on a single interface.
    if_watcher: Option<P::IfWatcher>,

    /// Whether the listener was closed and the stream should terminate.
    is_closed: bool,

    /// Pending event to reported.
    pending_event: Option<<Self as Stream>::Item>,

    /// The stream must be awaken after it has been closed to deliver the last event.
    close_listener_waker: Option<Waker>,

    listening_addresses: HashSet<IpAddr>,
}

impl<P: Provider> Listener<P> {
    fn new(
        listener_id: ListenerId,
        socket: UdpSocket,
        endpoint: quinn::Endpoint,
        handshake_timeout: Duration,
        inbound_address_validation: InboundAddressValidation,
        version: ProtocolVersion,
    ) -> Result<Self, Error> {
        let if_watcher;
        let pending_event;
        let mut listening_addresses = HashSet::new();
        let local_addr = socket.local_addr()?;
        if local_addr.ip().is_unspecified() {
            if_watcher = Some(P::new_if_watcher()?);
            pending_event = None;
        } else {
            if_watcher = None;
            listening_addresses.insert(local_addr.ip());
            let ma = socketaddr_to_multiaddr(&local_addr, version);
            pending_event = Some(TransportEvent::NewAddress {
                listener_id,
                listen_addr: ma,
            })
        }

        let endpoint_c = endpoint.clone();
        let accept = async move { endpoint_c.accept().await }.boxed();

        Ok(Listener {
            endpoint,
            socket,
            accept,
            listener_id,
            version,
            handshake_timeout,
            retry_limiter: InboundRetryLimiter::new(inbound_address_validation),
            if_watcher,
            is_closed: false,
            pending_event,
            close_listener_waker: None,
            listening_addresses,
        })
    }

    /// Report the listener as closed in a [`TransportEvent::ListenerClosed`] and
    /// terminate the stream.
    fn close(&mut self, reason: Result<(), Error>) {
        if self.is_closed {
            return;
        }
        self.endpoint.close(From::from(0u32), &[]);
        self.pending_event = Some(TransportEvent::ListenerClosed {
            listener_id: self.listener_id,
            reason,
        });
        self.is_closed = true;

        // Wake the stream to deliver the last event.
        if let Some(waker) = self.close_listener_waker.take() {
            waker.wake();
        }
    }

    /// Clone underlying socket (for hole punching).
    fn try_clone_socket(&self) -> std::io::Result<UdpSocket> {
        self.socket.try_clone()
    }

    fn socket_addr(&self) -> SocketAddr {
        self.socket
            .local_addr()
            .expect("Cannot fail because the socket is bound")
    }

    /// Poll for a next If Event.
    fn poll_if_addr(&mut self, cx: &mut Context<'_>) -> Poll<<Self as Stream>::Item> {
        let endpoint_addr = self.socket_addr();
        let Some(if_watcher) = self.if_watcher.as_mut() else {
            return Poll::Pending;
        };
        loop {
            match ready!(P::poll_if_event(if_watcher, cx)) {
                Ok(IfEvent::Up(inet)) => {
                    if let Some(listen_addr) =
                        ip_to_listenaddr(&endpoint_addr, inet.addr(), self.version)
                    {
                        tracing::debug!(
                            address=%listen_addr,
                            "New listen address"
                        );
                        self.listening_addresses.insert(inet.addr());
                        return Poll::Ready(TransportEvent::NewAddress {
                            listener_id: self.listener_id,
                            listen_addr,
                        });
                    }
                }
                Ok(IfEvent::Down(inet)) => {
                    if let Some(listen_addr) =
                        ip_to_listenaddr(&endpoint_addr, inet.addr(), self.version)
                    {
                        tracing::debug!(
                            address=%listen_addr,
                            "Expired listen address"
                        );
                        self.listening_addresses.remove(&inet.addr());
                        return Poll::Ready(TransportEvent::AddressExpired {
                            listener_id: self.listener_id,
                            listen_addr,
                        });
                    }
                }
                Err(err) => {
                    return Poll::Ready(TransportEvent::ListenerError {
                        listener_id: self.listener_id,
                        error: err.into(),
                    });
                }
            }
        }
    }
}

impl<P: Provider> Stream for Listener<P> {
    type Item = TransportEvent<<GenTransport<P> as Transport>::ListenerUpgrade, Error>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if let Some(event) = self.pending_event.take() {
                return Poll::Ready(Some(event));
            }
            if self.is_closed {
                return Poll::Ready(None);
            }
            if let Poll::Ready(event) = self.poll_if_addr(cx) {
                return Poll::Ready(Some(event));
            }

            match self.accept.poll_unpin(cx) {
                Poll::Ready(Some(mut incoming)) => {
                    let endpoint = self.endpoint.clone();
                    self.accept = async move { endpoint.accept().await }.boxed();

                    // Validate the source address before starting the handshake if
                    // the rate of unvalidated connection attempts from that source
                    // requires it. The Retry packet is stateless: no connection state
                    // is kept and no handshake cryptography is performed until the
                    // remote echoes the address-bound token back in a second Initial.
                    if !incoming.remote_address_validated() {
                        let remote = incoming.remote_address();
                        if !self.retry_limiter.allow_without_retry(remote.ip()) {
                            match incoming.retry() {
                                Ok(()) => {
                                    tracing::trace!(
                                        %remote,
                                        "Sent Retry to validate inbound address"
                                    );
                                    continue;
                                }
                                // `quinn::Incoming::may_retry` guarantees that an unvalidated
                                // address is always retryable, so
                                // `retry()` cannot fail here. Fall back to letting the
                                // connection proceed to the handshake rather than dropping it.
                                Err(retry_error) => {
                                    incoming = retry_error.into_incoming();
                                }
                            }
                        }
                    }

                    let local_addr = socketaddr_to_multiaddr(&self.socket_addr(), self.version);
                    let remote_addr = incoming.remote_address();
                    let send_back_addr = socketaddr_to_multiaddr(&remote_addr, self.version);

                    // Deliberately do not call quinn's '`incoming.accept()` here,
                    // it performs the first step of the handshake, ClientHello processing,
                    // and certificate and signature generation, which is the
                    // crypto-heavy part of an inbound connection. run it on the
                    // first poll of the upgrade future instead, on the
                    // connection pool's per-connection task, not on the swarm task.
                    let event = TransportEvent::Incoming {
                        upgrade: Incoming::new(incoming, self.handshake_timeout),
                        local_addr,
                        send_back_addr,
                        listener_id: self.listener_id,
                    };
                    return Poll::Ready(Some(event));
                }
                Poll::Ready(None) => {
                    self.close(Ok(()));
                    continue;
                }
                Poll::Pending => {}
            };

            self.close_listener_waker = Some(cx.waker().clone());

            return Poll::Pending;
        }
    }
}

impl<P: Provider> fmt::Debug for Listener<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Listener")
            .field("listener_id", &self.listener_id)
            .field("handshake_timeout", &self.handshake_timeout)
            .field("retry_limiter", &self.retry_limiter)
            .field("is_closed", &self.is_closed)
            .field("pending_event", &self.pending_event)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProtocolVersion {
    V1, // i.e. RFC9000
    Draft29,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SocketFamily {
    Ipv4,
    Ipv6,
}

impl SocketFamily {
    fn is_same(a: &IpAddr, b: &IpAddr) -> bool {
        matches!(
            (a, b),
            (IpAddr::V4(_), IpAddr::V4(_)) | (IpAddr::V6(_), IpAddr::V6(_))
        )
    }
}

impl From<IpAddr> for SocketFamily {
    fn from(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(_) => SocketFamily::Ipv4,
            IpAddr::V6(_) => SocketFamily::Ipv6,
        }
    }
}

/// Turn an [`IpAddr`] reported by the interface watcher into a
/// listen-address for the endpoint.
///
/// For this, the `ip` is combined with the port that the endpoint
/// is actually bound.
///
/// Returns `None` if the `ip` is not the same socket family as the
/// address that the endpoint is bound to.
fn ip_to_listenaddr(
    endpoint_addr: &SocketAddr,
    ip: IpAddr,
    version: ProtocolVersion,
) -> Option<Multiaddr> {
    // True if either both addresses are Ipv4 or both Ipv6.
    if !SocketFamily::is_same(&endpoint_addr.ip(), &ip) {
        return None;
    }
    let socket_addr = SocketAddr::new(ip, endpoint_addr.port());
    Some(socketaddr_to_multiaddr(&socket_addr, version))
}

/// Tries to turn a QUIC multiaddress into a UDP [`SocketAddr`]. Returns None if the format
/// of the multiaddr is wrong.
fn multiaddr_to_socketaddr(
    addr: &Multiaddr,
    support_draft_29: bool,
) -> Option<(SocketAddr, ProtocolVersion, Option<PeerId>)> {
    let mut iter = addr.iter();
    let proto1 = iter.next()?;
    let proto2 = iter.next()?;
    let proto3 = iter.next()?;

    let mut peer_id = None;
    for proto in iter {
        match proto {
            Protocol::P2p(id) => {
                peer_id = Some(id);
            }
            _ => return None,
        }
    }
    let version = match proto3 {
        Protocol::QuicV1 => ProtocolVersion::V1,
        Protocol::Quic if support_draft_29 => ProtocolVersion::Draft29,
        _ => return None,
    };

    match (proto1, proto2) {
        (Protocol::Ip4(ip), Protocol::Udp(port)) => {
            Some((SocketAddr::new(ip.into(), port), version, peer_id))
        }
        (Protocol::Ip6(ip), Protocol::Udp(port)) => {
            Some((SocketAddr::new(ip.into(), port), version, peer_id))
        }
        _ => None,
    }
}

/// Turns an IP address and port into the corresponding QUIC multiaddr.
fn socketaddr_to_multiaddr(socket_addr: &SocketAddr, version: ProtocolVersion) -> Multiaddr {
    let quic_proto = match version {
        ProtocolVersion::V1 => Protocol::QuicV1,
        ProtocolVersion::Draft29 => Protocol::Quic,
    };
    Multiaddr::empty()
        .with(socket_addr.ip().into())
        .with(Protocol::Udp(socket_addr.port()))
        .with(quic_proto)
}

#[cfg(test)]
#[cfg(feature = "tokio")]
mod tests {
    use futures::future::poll_fn;

    use super::*;

    #[test]
    fn multiaddr_to_udp_conversion() {
        assert!(
            multiaddr_to_socketaddr(
                &"/ip4/127.0.0.1/udp/1234".parse::<Multiaddr>().unwrap(),
                true
            )
            .is_none()
        );

        assert_eq!(
            multiaddr_to_socketaddr(
                &"/ip4/127.0.0.1/udp/12345/quic-v1"
                    .parse::<Multiaddr>()
                    .unwrap(),
                false
            ),
            Some((
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 12345,),
                ProtocolVersion::V1,
                None
            ))
        );
        assert_eq!(
            multiaddr_to_socketaddr(
                &"/ip4/255.255.255.255/udp/8080/quic-v1"
                    .parse::<Multiaddr>()
                    .unwrap(),
                false
            ),
            Some((
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(255, 255, 255, 255)), 8080,),
                ProtocolVersion::V1,
                None
            ))
        );
        assert_eq!(
            multiaddr_to_socketaddr(
                &"/ip4/127.0.0.1/udp/55148/quic-v1/p2p/12D3KooW9xk7Zp1gejwfwNpfm6L9zH5NL4Bx5rm94LRYJJHJuARZ"
                    .parse::<Multiaddr>()
                    .unwrap(), false
            ),
            Some((SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
                55148,
            ), ProtocolVersion::V1, Some("12D3KooW9xk7Zp1gejwfwNpfm6L9zH5NL4Bx5rm94LRYJJHJuARZ".parse().unwrap())))
        );
        assert_eq!(
            multiaddr_to_socketaddr(
                &"/ip6/::1/udp/12345/quic-v1".parse::<Multiaddr>().unwrap(),
                false
            ),
            Some((
                SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1)), 12345,),
                ProtocolVersion::V1,
                None
            ))
        );
        assert_eq!(
            multiaddr_to_socketaddr(
                &"/ip6/ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff/udp/8080/quic-v1"
                    .parse::<Multiaddr>()
                    .unwrap(),
                false
            ),
            Some((
                SocketAddr::new(
                    IpAddr::V6(Ipv6Addr::new(
                        65535, 65535, 65535, 65535, 65535, 65535, 65535, 65535,
                    )),
                    8080,
                ),
                ProtocolVersion::V1,
                None
            ))
        );

        assert!(
            multiaddr_to_socketaddr(
                &"/ip4/127.0.0.1/udp/1234/quic".parse::<Multiaddr>().unwrap(),
                false
            )
            .is_none()
        );
        assert_eq!(
            multiaddr_to_socketaddr(
                &"/ip4/127.0.0.1/udp/1234/quic".parse::<Multiaddr>().unwrap(),
                true
            ),
            Some((
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 1234,),
                ProtocolVersion::Draft29,
                None
            ))
        );
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn test_close_listener() {
        let keypair = libp2p_identity::Keypair::generate_ed25519();
        let config = Config::new(&keypair);
        let mut transport = crate::tokio::Transport::new(config);
        assert!(
            poll_fn(|cx| Pin::new(&mut transport).as_mut().poll(cx))
                .now_or_never()
                .is_none()
        );

        // Run test twice to check that there is no unexpected behaviour if `Transport.listener`
        // is temporarily empty.
        for _ in 0..2 {
            let id = ListenerId::next();
            transport
                .listen_on(id, "/ip4/0.0.0.0/udp/0/quic-v1".parse().unwrap())
                .unwrap();

            match poll_fn(|cx| Pin::new(&mut transport).as_mut().poll(cx)).await {
                TransportEvent::NewAddress {
                    listener_id,
                    listen_addr,
                } => {
                    assert_eq!(listener_id, id);
                    assert!(
                        matches!(listen_addr.iter().next(), Some(Protocol::Ip4(a)) if !a.is_unspecified())
                    );
                    assert!(
                        matches!(listen_addr.iter().nth(1), Some(Protocol::Udp(port)) if port != 0)
                    );
                    assert!(matches!(listen_addr.iter().nth(2), Some(Protocol::QuicV1)));
                }
                e => panic!("Unexpected event: {e:?}"),
            }
            assert!(transport.remove_listener(id), "Expect listener to exist.");
            match poll_fn(|cx| Pin::new(&mut transport).as_mut().poll(cx)).await {
                TransportEvent::ListenerClosed {
                    listener_id,
                    reason: Ok(()),
                } => {
                    assert_eq!(listener_id, id);
                }
                e => panic!("Unexpected event: {e:?}"),
            }
            // Poll once again so that the listener has the chance to return `Poll::Ready(None)` and
            // be removed from the list of listeners.
            assert!(
                poll_fn(|cx| Pin::new(&mut transport).as_mut().poll(cx))
                    .now_or_never()
                    .is_none()
            );
            assert!(transport.listeners.is_empty());
        }
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn test_dialer_drop() {
        let keypair = libp2p_identity::Keypair::generate_ed25519();
        let config = Config::new(&keypair);
        let mut transport = crate::tokio::Transport::new(config);

        let _dial = transport
            .dial(
                "/ip4/123.45.67.8/udp/1234/quic-v1".parse().unwrap(),
                DialOpts {
                    role: Endpoint::Dialer,
                    port_use: PortUse::Reuse,
                },
            )
            .unwrap();

        assert!(transport.dialer.contains_key(&SocketFamily::Ipv4));
        assert!(!transport.dialer.contains_key(&SocketFamily::Ipv6));

        // Start listening so that the dialer and driver are dropped.
        transport
            .listen_on(
                ListenerId::next(),
                "/ip4/0.0.0.0/udp/0/quic-v1".parse().unwrap(),
            )
            .unwrap();
        assert!(!transport.dialer.contains_key(&SocketFamily::Ipv4));
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn test_listens_ipv4_ipv6_separately() {
        let keypair = libp2p_identity::Keypair::generate_ed25519();
        let config = Config::new(&keypair);
        let mut transport = crate::tokio::Transport::new(config);
        let port = {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket.local_addr().unwrap().port()
        };

        transport
            .listen_on(
                ListenerId::next(),
                format!("/ip4/0.0.0.0/udp/{port}/quic-v1").parse().unwrap(),
            )
            .unwrap();
        transport
            .listen_on(
                ListenerId::next(),
                format!("/ip6/::/udp/{port}/quic-v1").parse().unwrap(),
            )
            .unwrap();
    }
}
