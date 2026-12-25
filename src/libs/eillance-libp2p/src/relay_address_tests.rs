//! Checks which address the embedded TURN server hands out, using a real server and client on the loopback interface.

use super::*;
use crate::event_loop::handle_command;
use libp2p::identity;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use turn::client::{Client, ClientConfig};
use webrtc_util::Conn;

const OWN: &str = "1.2.3.4";
const OTHER: &str = "9.9.9.9";

struct TestNode {
  state: EventLoopState,
  swarm: Swarm<MercuryBehaviour>,
  tx: mpsc::UnboundedSender<Command>,
  rx: mpsc::UnboundedReceiver<Command>,
  callbacks: Callbacks,
  role: NodeRole,
}

fn addr(ip: &str) -> Multiaddr {
  format!("/ip4/{ip}/tcp/10807").parse().unwrap()
}

impl TestNode {
  fn new(role: NodeRole, listed_bootstraps: &[&str]) -> Self {
    let callbacks = Callbacks::default();
    let (tx, rx) = mpsc::unbounded_channel();
    // Port 0: any free port.
    let mut state = EventLoopState::new(role, callbacks.clone(), Some(0), None);
    state.is_turn_eligible = true;
    state.bootstrap_addrs = listed_bootstraps.iter().map(|ip| addr(ip)).collect();
    let swarm = crate::ffi::build_swarm(identity::Keypair::generate_ed25519(), role, false).unwrap();
    Self {
      state,
      swarm,
      tx,
      rx,
      callbacks,
      role,
    }
  }

  /// A peer tells the node under which address it sees it. Anyone can claim anything here.
  fn peer_reports(&mut self, ip: &str) {
    handle_new_external_addr_candidate(addr(ip), &mut self.state, &self.callbacks, self.role, &self.tx);
  }

  /// Other peers managed to dial the node back at this address.
  fn autonat_confirms(&mut self, ip: &str) {
    let event = autonat::Event::StatusChanged {
      old: autonat::NatStatus::Unknown,
      new: autonat::NatStatus::Public(addr(ip)),
    };
    handle_autonat(
      event,
      &mut self.state,
      &mut self.swarm,
      &self.tx,
      &self.callbacks,
      self.role,
    );
  }

  /// Lets TURN servers that are being started finish, and returns how many did.
  async fn settle(&mut self) -> usize {
    let mut started = 0;
    while let Ok(Some(cmd)) = tokio::time::timeout(Duration::from_millis(300), self.rx.recv()).await {
      started += matches!(cmd, Command::TurnServerStarted { .. }) as usize;
      handle_command(cmd, &mut self.state, &mut self.swarm, &self.tx, &self.callbacks);
    }
    started
  }

  /// The address given to clients that ask for a relay.
  fn advertised(&self) -> Option<String> {
    self.state.turn_port?;
    self.state.public_ip.as_ref().map(|ip| ip.to_string())
  }

  /// The address of an actual relay allocation, i.e. where the other side of a call would send its audio.
  async fn allocate(&self) -> String {
    self.state.turn_auth.add_user("user".into(), "password".into());
    let client = Client::new(ClientConfig {
      stun_serv_addr: String::new(),
      turn_serv_addr: format!("127.0.0.1:{}", self.state.turn_port.unwrap()),
      username: "user".into(),
      password: "password".into(),
      realm: "mercury".into(),
      software: String::new(),
      rto_in_ms: 0,
      conn: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
      vnet: None,
    })
    .await
    .unwrap();
    client.listen().await.unwrap();
    let relay = client.allocate().await.unwrap();
    let ip = relay.local_addr().unwrap().ip().to_string();
    client.close().await.unwrap();
    ip
  }
}

#[tokio::test]
async fn default_node_relays_on_its_own_address() {
  // Default nodes find themselves in the list of bootstrap nodes.
  let mut node = TestNode::new(NodeRole::BootstrapNode, &[OWN, OTHER]);
  node.autonat_confirms(OWN);
  node.settle().await;

  assert_eq!(node.advertised().as_deref(), Some(OWN));
  assert_eq!(node.allocate().await, OWN);
}

#[tokio::test]
async fn unroutable_reports_are_ignored() {
  let mut node = TestNode::new(NodeRole::BootstrapNode, &[OWN]);
  // 198.18.0.0/15 is what clients behind a "fake IP" proxy see instead of the real address.
  for ip in [
    "198.18.1.119",
    "127.0.0.1",
    "0.0.0.0",
    "169.254.1.1",
    "192.0.2.1",
    "224.0.0.1",
  ] {
    node.peer_reports(ip);
    node.settle().await;
    assert_eq!(node.advertised(), None, "{ip}");
  }

  node.peer_reports(OWN);
  node.settle().await;
  assert_eq!(node.advertised().as_deref(), Some(OWN));
}

#[tokio::test]
async fn wrong_report_is_corrected_while_the_server_runs() {
  let mut node = TestNode::new(NodeRole::BootstrapNode, &[]);
  node.peer_reports(OTHER);
  node.settle().await;
  let port = node.state.turn_port;
  assert!(port.is_some());

  node.autonat_confirms(OWN);
  node.peer_reports(OTHER);
  node.settle().await;
  assert_eq!(node.advertised().as_deref(), Some(OWN));
  assert_eq!(node.state.turn_port, port);
  assert_eq!(node.allocate().await, OWN);
}

#[tokio::test]
async fn address_confirmed_during_startup_wins() {
  let mut node = TestNode::new(NodeRole::BootstrapNode, &[]);
  node.peer_reports(OTHER);
  node.autonat_confirms(OWN);

  assert_eq!(node.settle().await, 1);
  assert_eq!(node.advertised().as_deref(), Some(OWN));
  assert_eq!(node.allocate().await, OWN);
}

#[tokio::test]
async fn private_address_is_used_until_a_public_one_is_known() {
  let mut node = TestNode::new(NodeRole::BootstrapNode, &[]);
  node.peer_reports("192.168.1.5");
  node.settle().await;
  assert_eq!(node.advertised().as_deref(), Some("192.168.1.5"));

  node.peer_reports(OWN);
  node.peer_reports("192.168.1.5");
  node.settle().await;
  assert_eq!(node.advertised().as_deref(), Some(OWN));
}

#[tokio::test]
async fn unreachable_node_stays_off_until_it_is_reachable_again() {
  let mut node = TestNode::new(NodeRole::BootstrapNode, &[]);
  node.autonat_confirms(OWN);
  node.settle().await;
  assert!(node.advertised().is_some());

  let event = autonat::Event::StatusChanged {
    old: autonat::NatStatus::Public(addr(OWN)),
    new: autonat::NatStatus::Private,
  };
  handle_autonat(
    event,
    &mut node.state,
    &mut node.swarm,
    &node.tx,
    &node.callbacks,
    node.role,
  );
  node.peer_reports(OWN);
  node.settle().await;
  assert_eq!(node.advertised(), None);

  node.autonat_confirms(OWN);
  node.settle().await;
  assert_eq!(node.advertised().as_deref(), Some(OWN));
}

#[tokio::test]
async fn client_does_not_take_the_address_of_its_bootstrap_node() {
  let mut client = TestNode::new(NodeRole::DesktopClient, &[OTHER]);
  client.autonat_confirms(OTHER);
  client.settle().await;
  assert_eq!(client.advertised(), None);

  client.autonat_confirms(OWN);
  client.settle().await;
  assert_eq!(client.advertised().as_deref(), Some(OWN));
}
