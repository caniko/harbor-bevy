//! Integration tests for WebRTC Direct networking through thespan.

#![cfg(feature = "webrtc")]

use std::time::{Duration, Instant};

use thespan::actor::commands::NetworkCommand;
#[cfg(feature = "legacy-raw-codec")]
use thespan::actor::commands::SendTarget;
use thespan::actor::events::ActorEvent;
use thespan::config::{TransportType, WebRtcConfig};
use thespan::handle::NetworkHandle;
use thespan::{Multiaddr, PeerId};

struct ActorGuard {
    handle: Option<NetworkHandle>,
}

impl ActorGuard {
    fn new(handle: NetworkHandle) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    fn handle(&self) -> &NetworkHandle {
        self.handle.as_ref().expect("actor handle present")
    }
}

impl Drop for ActorGuard {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };

        handle.command.kill();
    }
}

fn wait_for_listen_addr(handle: &NetworkHandle, timeout: Duration) -> Multiaddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match handle.event_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ActorEvent::ListenStarted { addr }) => return addr,
            Ok(ActorEvent::Error { error, .. }) => {
                panic!("network actor error before listen: {error}")
            }
            Ok(_) => {}
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                panic!("network actor event channel disconnected before listen")
            }
        }
    }

    panic!("timed out waiting for ListenStarted");
}

fn wait_for_peer_connected(handle: &NetworkHandle, timeout: Duration) -> PeerId {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match handle.event_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ActorEvent::PeerConnected { peer_id, .. }) => return peer_id,
            Ok(ActorEvent::Error { error, .. }) => {
                panic!("network actor error before connection: {error}")
            }
            Ok(_) => {}
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                panic!("network actor event channel disconnected before connection")
            }
        }
    }

    panic!("timed out waiting for PeerConnected");
}

#[cfg(feature = "legacy-raw-codec")]
fn wait_for_message(handle: &NetworkHandle, timeout: Duration) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match handle.event_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ActorEvent::MessageReceived { payload, .. }) => return payload,
            Ok(ActorEvent::Error { error, .. }) => {
                panic!("network actor error before message: {error}")
            }
            Ok(_) => {}
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                panic!("network actor event channel disconnected before message")
            }
        }
    }

    panic!("timed out waiting for MessageReceived");
}

fn loopback_addr(listen_addr: Multiaddr) -> Multiaddr {
    let addr = listen_addr.to_string();
    addr.replacen("/ip4/0.0.0.0/", "/ip4/127.0.0.1/", 1)
        .parse()
        .expect("valid loopback WebRTC multiaddr")
}

fn spawn_peer(dial_addr: Option<Multiaddr>) -> ActorGuard {
    ActorGuard::new(
        thespan::spawn_network_actor_with_keypair(
            TransportType::WebRtc(WebRtcConfig {
                listen_port: 0,
                protocol: "/thespan/webrtc-e2e/1.0.0".into(),
                dial_addr,
                gossipsub_enabled: false,
                certificate_pem: None,
            }),
            thespan::identity::Keypair::generate_ed25519(),
            None,
        )
        .expect("spawn WebRTC peer"),
    )
}

#[test]
fn webrtc_direct_actors_connect() {
    let _ = env_logger::builder().is_test(true).try_init();

    let peer_a = spawn_peer(None);
    let listen_addr = wait_for_listen_addr(peer_a.handle(), Duration::from_secs(10));
    let dial_addr = loopback_addr(listen_addr);
    let peer_b = spawn_peer(Some(dial_addr));

    let peer_b_id = wait_for_peer_connected(peer_a.handle(), Duration::from_secs(10));
    let peer_a_id = wait_for_peer_connected(peer_b.handle(), Duration::from_secs(10));

    assert_eq!(peer_a_id, peer_a.handle().local_peer_id);
    assert_eq!(peer_b_id, peer_b.handle().local_peer_id);

    #[cfg(feature = "legacy-raw-codec")]
    {
        let payload = b"hello over webrtc direct".to_vec();
        peer_a
            .handle()
            .send(NetworkCommand::SendMessage {
                payload: payload.clone(),
                target: SendTarget::Peer(peer_b_id),
            })
            .expect("queue legacy message");
        assert_eq!(
            wait_for_message(peer_b.handle(), Duration::from_secs(10)),
            payload
        );
    }
}

#[test]
fn webrtc_direct_actors_connect_on_dial_command() {
    let _ = env_logger::builder().is_test(true).try_init();

    let listener = spawn_peer(None);
    let dialer = spawn_peer(None);
    let timeout = Duration::from_secs(10);
    let listener = listener.handle();
    let dialer = dialer.handle();
    let addr = loopback_addr(wait_for_listen_addr(listener, timeout));
    wait_for_listen_addr(dialer, timeout);

    dialer
        .send(NetworkCommand::Dial {
            peer_id: listener.local_peer_id,
            addr,
        })
        .expect("queue post-startup dial");

    assert_eq!(
        wait_for_peer_connected(dialer, timeout),
        listener.local_peer_id
    );
    assert_eq!(
        wait_for_peer_connected(listener, timeout),
        dialer.local_peer_id
    );
}
