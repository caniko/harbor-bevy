//! Discovery client for the Thespan libp2p rendezvous service.
//!
//! ```text
//! ┌─ Client (this crate) ───────────────────────────────────────┐
//! │  background tokio task drives the swarm                     │
//! │  ↓                                                          │
//! │  Command channel ⇄ public async API (announce/discover/…)   │
//! └─────────────────────────────────────────────────────────────┘
//! ```
//!
//! The client is dial-only against rendezvous servers: it does not run a
//! relay hop, does not announce on Kademlia, and does not accept inbound
//! rendezvous requests. It does run `relay::client` + `dcutr` so that
//! application dials to *other peers* can use
//! the same swarm for hole punching.

pub mod codec;
mod sign;
mod swarm;

use futures::StreamExt;
use libp2p::{Multiaddr, PeerId, Swarm, identity::Keypair, request_response, swarm::SwarmEvent};
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;
use swarm::{ClientBehaviour, ClientBehaviourEvent};
use thespan_rendezvous_proto::{
    DiscoverRequest, ErrorCode, Frame, HeartbeatRequest, LobbyEntry, Namespace, PeerTicket,
    RegisterRequest, UnregisterRequest,
};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::time::Instant;
use tracing::{debug, warn};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("client task has shut down")]
    Shutdown,
    #[error("server returned error: {0:?} — {1}")]
    Server(ErrorCode, String),
    #[error("protocol violation: {0}")]
    Protocol(&'static str),
    #[error("sign: {0}")]
    Sign(#[from] sign::SignError),
    #[error("swarm: {0}")]
    Swarm(String),
    #[error("timeout awaiting response")]
    Timeout,
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub keypair: Keypair,
    /// Multiaddrs of known rendezvous servers to dial. At least one required.
    pub bootstraps: Vec<Multiaddr>,
    /// Per-request response timeout.
    pub request_timeout: Duration,
}

impl ClientConfig {
    pub fn new(keypair: Keypair, bootstraps: Vec<Multiaddr>) -> Self {
        Self {
            keypair,
            bootstraps,
            request_timeout: Duration::from_secs(10),
        }
    }
}

type Reply = oneshot::Receiver<Result<Frame, ClientError>>;

// The relay reuses the registration ID when replacing a signer + namespace.
// Only this client's generation distinguishes successive owners of that key.
struct Registration {
    cmd_tx: mpsc::Sender<Command>,
    keypair: Keypair,
    peer: PeerId,
    namespace: Namespace,
    generation: u64,
    ttl_secs: u32,
    expires: Option<Instant>,
}

impl Registration {
    async fn grant(&mut self, reply: Reply, sent: Instant) -> Result<Duration, ClientError> {
        match reply.await.map_err(|_| ClientError::Shutdown)?? {
            Frame::RegisterAck(ack) => {
                self.ttl_secs = ack.granted_ttl_secs;
                let ttl = Duration::from_secs(self.ttl_secs.into());
                // The relay starts the lease before its acknowledgement arrives.
                self.expires = Some(sent + ttl);
                Ok(ttl)
            }
            Frame::Error(e) => Err(ClientError::Server(e.code, e.detail)),
            _ => Err(ClientError::Protocol("expected RegisterAck")),
        }
    }

    async fn heartbeat(&mut self) -> Result<(), ClientError> {
        let req = HeartbeatRequest {
            namespace: self.namespace.clone(),
            ttl_secs: self.ttl_secs,
        };
        let env = sign::seal(&self.keypair, &req)?;
        let sent = Instant::now();
        let reply = Client::request(&self.cmd_tx, self.peer, Frame::Heartbeat(env)).await?;
        self.grant(reply, sent).await?;
        debug!("heartbeat ok");
        Ok(())
    }

    async fn withdraw(&mut self) -> Result<(), ClientError> {
        self.expires = None;
        let req = UnregisterRequest {
            namespace: self.namespace.clone(),
        };
        let env = sign::seal(&self.keypair, &req)?;
        let reply = Client::request(&self.cmd_tx, self.peer, Frame::Unregister(env)).await?;
        reply.await.map_err(|_| ClientError::Shutdown)??;
        Ok(())
    }
}

pub struct Client {
    cmd_tx: mpsc::Sender<Command>,
    keypair: Keypair,
    registrations: Mutex<HashMap<(PeerId, Namespace), Weak<Mutex<Registration>>>>,
    request_timeout: Duration,
}

#[allow(clippy::large_enum_variant)]
enum Command {
    Send {
        peer: PeerId,
        frame: Frame,
        respond: oneshot::Sender<Result<Frame, ClientError>>,
    },
    /// First connected bootstrap peer. Resolves once the swarm has at least
    /// one connection to a rendezvous server.
    AnyPeer { respond: oneshot::Sender<PeerId> },
}

impl Client {
    pub async fn start(config: ClientConfig) -> Result<Self, ClientError> {
        if config.bootstraps.is_empty() {
            return Err(ClientError::Protocol(
                "at least one bootstrap address required",
            ));
        }

        let keypair = config.keypair;
        let mut swarm = client_swarm(keypair.clone())?;

        for (index, addr) in config.bootstraps.iter().enumerate() {
            if index > 0 {
                let delay = bootstrap_dial_delay(index);
                debug!(%addr, ?delay, "staggering bootstrap dial");
                tokio::time::sleep(delay).await;
            }
            if let Err(e) = swarm.dial(addr.clone()) {
                warn!(%addr, ?e, "initial dial failed");
            }
        }

        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>(64);
        tokio::spawn(run_swarm(swarm, cmd_rx));

        Ok(Self {
            cmd_tx,
            keypair,
            registrations: Mutex::default(),
            request_timeout: config.request_timeout,
        })
    }

    async fn registration(&self, peer: PeerId, namespace: &Namespace) -> Arc<Mutex<Registration>> {
        let mut slots = self.registrations.lock().await;
        slots.retain(|_, slot| slot.strong_count() > 0);
        let slot = slots.entry((peer, namespace.clone())).or_default();
        if let Some(active) = slot.upgrade() {
            return active;
        }
        let active = Arc::new(Mutex::new(Registration {
            cmd_tx: self.cmd_tx.clone(),
            keypair: self.keypair.clone(),
            peer,
            namespace: namespace.clone(),
            generation: 0,
            ttl_secs: 0,
            expires: None,
        }));
        *slot = Arc::downgrade(&active);
        active
    }

    async fn request(
        cmd_tx: &mpsc::Sender<Command>,
        peer: PeerId,
        frame: Frame,
    ) -> Result<Reply, ClientError> {
        let (tx, rx) = oneshot::channel();
        cmd_tx
            .send(Command::Send {
                peer,
                frame,
                respond: tx,
            })
            .await
            .map_err(|_| ClientError::Shutdown)?;
        Ok(rx)
    }

    // A caller timeout does not cancel a request already handed to libp2p.
    // Mutations keep their key locked until the swarm replies or fails.
    async fn response<T>(
        &self,
        rx: oneshot::Receiver<Result<T, ClientError>>,
    ) -> Result<T, ClientError> {
        tokio::time::timeout(self.request_timeout, rx)
            .await
            .map_err(|_| ClientError::Timeout)?
            .map_err(|_| ClientError::Shutdown)?
    }

    async fn any_peer(&self) -> Result<PeerId, ClientError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(Command::AnyPeer { respond: tx })
            .await
            .map_err(|_| ClientError::Shutdown)?;
        rx.await.map_err(|_| ClientError::Shutdown)
    }

    /// Announce the local peer in `namespace`. The returned [`Announcement`]
    /// owns a heartbeat task; drop it to unregister. A successful replacement
    /// on this client at the same relay supersedes the earlier handle. Reuse
    /// one client per signing identity; separate clients cannot coordinate drops.
    pub async fn announce(
        &self,
        namespace: Namespace,
        ticket: PeerTicket,
        metadata: Vec<u8>,
        ttl: Duration,
    ) -> Result<Announcement, ClientError> {
        let peer = self.any_peer().await?;
        let registration = self.registration(peer, &namespace).await;
        let mut active = Arc::clone(&registration).lock_owned().await;

        // A slow rejection must not starve a renewal due during the replacement.
        // Refresh a short lease first, retaining the lock even on cancellation.
        if let Some(expires) = active.expires
            && expires.saturating_duration_since(Instant::now()) <= self.request_timeout
        {
            active = tokio::spawn(async move {
                if let Err(e) = active.heartbeat().await {
                    warn!(?e, "pre-replacement heartbeat failed");
                }
                active
            })
            .await
            .map_err(|_| ClientError::Shutdown)?;
        }

        // Sign only after waiting for previous mutations: envelopes expire.
        let req = RegisterRequest {
            namespace,
            ticket,
            ttl_secs: ttl.as_secs() as u32,
            metadata,
        };
        let env = sign::seal(&self.keypair, &req)?;
        let sent = Instant::now();
        let reply = Self::request(&self.cmd_tx, peer, Frame::Register(env)).await?;

        // Once dispatched, finish the transfer even if the caller goes away.
        // In that case drop_rx closes and withdraws only if still current.
        let (ready, registered) = oneshot::channel();
        let (drop_tx, drop_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let ttl = match active.grant(reply, sent).await {
                Ok(ttl) => ttl,
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            active.generation = active.generation.wrapping_add(1);
            let generation = active.generation;
            drop(active);
            let _ = ready.send(Ok(()));
            Announcement::maintain(registration, generation, ttl, drop_rx).await;
        });
        self.response(registered).await?;
        Ok(Announcement {
            _heartbeat: task,
            _drop_tx: drop_tx,
        })
    }

    pub async fn discover(&self, namespace: Namespace) -> Result<Vec<LobbyEntry>, ClientError> {
        let peer = self.any_peer().await?;
        let mut all = Vec::new();
        let mut cursor = Vec::new();
        loop {
            let req = DiscoverRequest {
                namespace: namespace.clone(),
                cursor: cursor.clone(),
                limit: 64,
            };
            let reply = Self::request(&self.cmd_tx, peer, Frame::Discover(req)).await?;
            let resp = self.response(reply).await?;
            match resp {
                Frame::DiscoverResponse(r) => {
                    all.extend(r.entries);
                    if r.next_cursor.is_empty() {
                        break;
                    }
                    cursor = r.next_cursor;
                }
                Frame::Error(e) => return Err(ClientError::Server(e.code, e.detail)),
                _ => return Err(ClientError::Protocol("expected DiscoverResponse")),
            }
        }
        Ok(all)
    }
}

fn client_swarm(keypair: Keypair) -> Result<Swarm<ClientBehaviour>, ClientError> {
    Ok(libp2p::SwarmBuilder::with_existing_identity(keypair)
        .with_tokio()
        .with_tcp(
            libp2p::tcp::Config::default().nodelay(true),
            libp2p::noise::Config::new,
            libp2p::yamux::Config::default,
        )
        .map_err(|e| ClientError::Swarm(format!("tcp: {e}")))?
        .with_quic()
        .with_relay_client(libp2p::noise::Config::new, libp2p::yamux::Config::default)
        .map_err(|e| ClientError::Swarm(format!("relay client: {e}")))?
        .with_behaviour(ClientBehaviour::new)
        .map_err(|e| ClientError::Swarm(format!("behaviour: {e}")))?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(60)))
        .build())
}

fn bootstrap_dial_delay(index: usize) -> Duration {
    const BASE_MILLIS: u64 = 100;
    let base = BASE_MILLIS.saturating_mul(index as u64);
    let percent = 75 + ((index as u64 * 37) % 51);
    Duration::from_millis((base.saturating_mul(percent) / 100).max(1))
}

/// Lifetime handle to an active announcement. Drop to unregister cleanly;
/// even without the explicit unregister, the server expires it via TTL.
pub struct Announcement {
    _heartbeat: tokio::task::JoinHandle<()>,
    _drop_tx: oneshot::Sender<()>,
}

impl Announcement {
    async fn maintain(
        registration: Arc<Mutex<Registration>>,
        generation: u64,
        ttl: Duration,
        mut drop_rx: oneshot::Receiver<()>,
    ) {
        // Heartbeat at half-TTL to comfortably stay before expiry.
        let interval = (ttl / 2).max(Duration::from_millis(500));
        let mut tick = tokio::time::interval_at(Instant::now() + interval, interval);
        loop {
            let withdrawing = tokio::select! {
                biased;
                _ = &mut drop_rx => true,
                _ = tick.tick() => false,
            };
            let mut active = registration.lock().await;
            if active.generation != generation {
                return;
            }
            if withdrawing {
                let _ = active.withdraw().await;
                return;
            }
            match active.heartbeat().await {
                Err(ClientError::Shutdown) => return,
                Err(e) => warn!(?e, "heartbeat failed"),
                Ok(()) => {}
            }
        }
    }
}

async fn run_swarm(mut swarm: Swarm<ClientBehaviour>, mut cmd_rx: mpsc::Receiver<Command>) {
    let mut pending = HashMap::new();
    let mut waiters_for_peer: Vec<oneshot::Sender<PeerId>> = Vec::new();

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { return };
                match cmd {
                    Command::Send { peer, frame, respond } => {
                        let id = swarm.behaviour_mut().rendezvous.send_request(&peer, frame);
                        pending.insert(id, respond);
                    }
                    Command::AnyPeer { respond } => {
                        // TCP and QUIC can share a peer. The swarm tracks the
                        // peer until its last live connection has closed.
                        if let Some(p) = swarm.connected_peers().next() {
                            let _ = respond.send(*p);
                        } else {
                            waiters_for_peer.push(respond);
                        }
                    }
                }
            }
            event = swarm.select_next_some() => {
                match event {
                    SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                        for w in waiters_for_peer.drain(..) {
                            let _ = w.send(peer_id);
                        }
                    }
                    SwarmEvent::Behaviour(ClientBehaviourEvent::Rendezvous(
                        request_response::Event::Message { message, .. },
                    )) => {
                        if let request_response::Message::Response { request_id, response } = message
                            && let Some(tx) = pending.remove(&request_id) {
                            let _ = tx.send(Ok(response));
                        }
                    }
                    SwarmEvent::Behaviour(ClientBehaviourEvent::Rendezvous(
                        request_response::Event::OutboundFailure { request_id, error, .. },
                    )) => {
                        if let Some(tx) = pending.remove(&request_id) {
                            let _ = tx.send(Err(ClientError::Server(
                                ErrorCode::Unavailable,
                                format!("outbound failure: {error}"),
                            )));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{FutureExt, future::BoxFuture};
    use thespan_rendezvous_proto::{PeerIdBytes, ProtoError, RegisterAck};

    type Announcing<'a> = BoxFuture<'a, Result<Announcement, ClientError>>;

    struct Relay {
        peer: PeerId,
        commands: mpsc::Receiver<Command>,
    }

    fn setup() -> (Client, Relay) {
        let (cmd_tx, commands) = mpsc::channel(8);
        let client = Client {
            cmd_tx,
            keypair: Keypair::generate_ed25519(),
            registrations: Mutex::default(),
            request_timeout: Duration::from_secs(5),
        };
        let relay = Relay {
            peer: PeerId::random(),
            commands,
        };
        (client, relay)
    }

    fn ack(granted_ttl_secs: u32) -> Frame {
        // Upsert returns the same ID for both handles.
        Frame::RegisterAck(RegisterAck {
            granted_ttl_secs,
            registration_id: 1,
        })
    }

    impl Relay {
        // Poll through peer selection so an empty queue proves the next
        // mutation is blocked, not just that its task hasn't been scheduled.
        fn begin<'a>(&mut self, client: &'a Client) -> Announcing<'a> {
            let ticket = PeerTicket {
                peer_id: PeerIdBytes(client.keypair.public().to_peer_id().to_bytes()),
                addrs: vec![],
                relay_hints: vec![],
            };
            let mut call = client
                .announce(
                    Namespace::new("lobby.public").unwrap(),
                    ticket,
                    vec![],
                    Duration::from_secs(60),
                )
                .boxed();
            assert!(call.as_mut().now_or_never().is_none());
            let Command::AnyPeer { respond } = self.commands.try_recv().unwrap() else {
                panic!("expected peer selection");
            };
            respond.send(self.peer).unwrap();
            assert!(call.as_mut().now_or_never().is_none());
            call
        }

        async fn receive(&mut self) -> Option<Command> {
            tokio::time::timeout(Duration::from_secs(5), self.commands.recv())
                .await
                .expect("registration task stalled")
        }

        async fn mutation(&mut self) -> (Frame, oneshot::Sender<Result<Frame, ClientError>>) {
            let Command::Send {
                peer,
                frame,
                respond,
            } = self.receive().await.unwrap()
            else {
                panic!("expected registration mutation");
            };
            assert_eq!(peer, self.peer);
            (frame, respond)
        }

        async fn register(&mut self) -> oneshot::Sender<Result<Frame, ClientError>> {
            let (frame, respond) = self.mutation().await;
            assert!(matches!(frame, Frame::Register(_)));
            respond
        }

        async fn unregister(&mut self) -> oneshot::Sender<Result<Frame, ClientError>> {
            let (frame, respond) = self.mutation().await;
            assert!(matches!(frame, Frame::Unregister(_)));
            respond
        }

        async fn accept(&mut self, call: Announcing<'_>) -> Announcement {
            let (result, ()) = tokio::join!(call, async {
                self.register().await.send(Ok(ack(60))).unwrap();
            });
            result.unwrap()
        }
    }

    #[tokio::test]
    async fn late_first_handle_cannot_withdraw_its_replacement() {
        let (client, mut relay) = setup();
        let first = relay.begin(&client);
        let response = relay.register().await;
        let second = relay.begin(&client);
        assert!(relay.commands.is_empty());
        response.send(Ok(ack(60))).unwrap();
        // Leave A's caller unpolled until B has committed and returned.
        let latest = relay.accept(second).await;
        let old = first.await.unwrap();
        drop(old._drop_tx);
        tokio::select! {
            result = old._heartbeat => result.unwrap(),
            _ = relay.receive() => panic!("stale handle sent a mutation"),
        }
        assert!(relay.commands.is_empty());
        drop(latest);
        drop(client);
        relay.unregister().await.send(Ok(ack(0))).unwrap();
        assert!(relay.receive().await.is_none());
    }

    #[tokio::test]
    async fn replacement_waits_for_unregister_reply() {
        let (client, mut relay) = setup();
        let first = relay.begin(&client);
        let old = relay.accept(first).await;
        drop(old._drop_tx);
        let withdrawal = relay.unregister().await;
        let next = relay.begin(&client);
        assert!(relay.commands.is_empty());
        withdrawal.send(Ok(ack(0))).unwrap();
        old._heartbeat.await.unwrap();
        drop(relay.accept(next).await);
        relay.unregister().await.send(Ok(ack(0))).unwrap();
    }

    #[tokio::test]
    async fn cancelling_a_dispatched_call_does_not_release_its_key() {
        let (client, mut relay) = setup();
        let first = relay.begin(&client);
        let response = relay.register().await;
        drop(first);
        let second = relay.begin(&client);
        assert!(relay.commands.is_empty());
        response.send(Ok(ack(60))).unwrap();
        drop(relay.accept(second).await);
        drop(client);
        relay.unregister().await.send(Ok(ack(0))).unwrap();
        assert!(relay.receive().await.is_none());
    }

    #[tokio::test]
    async fn failed_replacement_preserves_the_previous_owner() {
        let (client, mut relay) = setup();
        let first = relay.begin(&client);
        let old = relay.accept(first).await;
        let second = relay.begin(&client);
        drop(old);
        drop(relay.register().await);
        assert!(matches!(second.await, Err(ClientError::Shutdown)));
        relay.unregister().await.send(Ok(ack(0))).unwrap();
    }

    #[tokio::test]
    async fn short_grant_is_renewed_before_a_replacement_can_block_its_heartbeat() {
        let (mut client, mut relay) = setup();
        client.request_timeout = Duration::from_secs(10);
        let first = relay.begin(&client);
        relay.register().await.send(Ok(ack(6))).unwrap();
        let old = first.await.unwrap();

        let second = relay.begin(&client);
        let (frame, renewal) = relay.mutation().await;
        assert!(matches!(frame, Frame::Heartbeat(_)));
        assert!(relay.commands.is_empty());
        renewal.send(Ok(ack(6))).unwrap();
        let (result, ()) = tokio::join!(second, async {
            let refusal = Frame::Error(ProtoError::new(ErrorCode::Unavailable, "busy"));
            relay.register().await.send(Ok(refusal)).unwrap();
        });
        assert!(matches!(
            result,
            Err(ClientError::Server(ErrorCode::Unavailable, _))
        ));
        drop(old);
        relay.unregister().await.send(Ok(ack(0))).unwrap();
    }

    #[tokio::test]
    async fn rendezvous_peer_survives_closing_one_of_two_transports() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut relay = client_swarm(Keypair::generate_ed25519()).unwrap();
            let mut client = client_swarm(Keypair::generate_ed25519()).unwrap();
            let peer = *relay.local_peer_id();
            for addr in ["/ip4/127.0.0.1/tcp/0", "/ip4/127.0.0.1/udp/0/quic-v1"] {
                relay.listen_on(addr.parse().unwrap()).unwrap();
            }
            let mut first = None;
            loop {
                tokio::select! {
                    event = relay.select_next_some() => {
                        if let SwarmEvent::NewListenAddr { address, .. } = event {
                            client.dial(address).unwrap();
                        }
                    }
                    event = client.select_next_some() => match event {
                        SwarmEvent::ConnectionEstablished { connection_id, .. } => {
                            if let Some(id) = first {
                                assert!(client.close_connection(id));
                            } else {
                                first = Some(connection_id);
                            }
                        }
                        SwarmEvent::ConnectionClosed { num_established: 1, .. } => break,
                        _ => {}
                    }
                }
            }
            let (tx, rx) = mpsc::channel(1);
            tokio::spawn(run_swarm(client, rx));
            let (respond, reply) = oneshot::channel();
            tx.send(Command::AnyPeer { respond }).await.unwrap();
            assert_eq!(reply.await.unwrap(), peer);
        })
        .await
        .expect("surviving connection must satisfy discovery");
    }
}
