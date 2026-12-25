//! Runs real nodes on the loopback interface through the public API and checks what they log.

use crate::ffi::*;
use crate::node::Node;
use crate::types::Command;
use libp2p::{PeerId, identity};
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(20);

struct TestNode {
  ptr: *mut c_void,
  peer_id: PeerId,
  log: Box<Mutex<Vec<String>>>,
}

extern "C" fn on_log(context: *mut c_void, _level: i32, msg: *const c_char) {
  let log = unsafe { &*(context as *const Mutex<Vec<String>>) };
  let msg = unsafe { CStr::from_ptr(msg) }.to_string_lossy().into_owned();
  log.lock().unwrap().push(msg);
}

extern "C" fn on_providers(context: *mut c_void, _key_hex: *const c_char, providers_csv: *const c_char) {
  let log = unsafe { &*(context as *const Mutex<Vec<String>>) };
  let providers = unsafe { CStr::from_ptr(providers_csv) }.to_string_lossy();
  log.lock().unwrap().push(format!("Providers found: {providers}"));
}

impl TestNode {
  fn start(role: i32, isolated: bool, port: u16) -> Self {
    let key = identity::ed25519::Keypair::generate();
    let peer_id = identity::PublicKey::from(key.public()).to_peer_id();
    let log = Box::new(Mutex::new(Vec::new()));
    let null = std::ptr::null();

    let ptr = eillance_libp2p_node_new(key.secret().as_ref().as_ptr(), role);
    let context = &*log as *const Mutex<Vec<String>> as *mut c_void;
    let log_cb = on_log as *const c_void;
    let providers_cb = on_providers as *const c_void;
    eillance_libp2p_node_set_callbacks(ptr, context, null, null, null, log_cb, null, null, null, providers_cb);
    eillance_libp2p_node_set_isolated(ptr, isolated);
    eillance_libp2p_node_start(ptr);
    let addr = CString::new(format!("/ip4/127.0.0.1/tcp/{port}")).unwrap();
    eillance_libp2p_node_listen(ptr, addr.as_ptr());

    let node = Self { ptr, peer_id, log };
    node.wait_for("Listen Active");
    node
  }

  fn add_bootstrap(&self, port: u16) {
    let addr = CString::new(format!("/ip4/127.0.0.1/tcp/{port}")).unwrap();
    eillance_libp2p_node_add_bootstrap_node(self.ptr, addr.as_ptr());
  }

  fn lines(&self, pattern: &str) -> Vec<String> {
    let log = self.log.lock().unwrap();
    log.iter().filter(|l| l.contains(pattern)).cloned().collect()
  }

  fn wait_for(&self, pattern: &str) {
    let start = Instant::now();
    while self.lines(pattern).is_empty() {
      if start.elapsed() > TIMEOUT {
        // Release the lock before panicking: the node is still logging.
        let log = self.lines("").join("\n");
        panic!("'{pattern}' not logged by {}:\n{log}", self.peer_id);
      }
      std::thread::sleep(Duration::from_millis(50));
    }
  }

  fn is_connected(&self, peer: &TestNode) -> bool {
    let count = |event: &str| self.lines(&format!("Connection {event} with {}", peer.peer_id)).len();
    count("established") > count("closed")
  }

  /// Whether this node put an address which mentions `peer` into its routing table, from where it is given to others.
  fn routes_through(&self, peer: &TestNode) -> bool {
    let id = peer.peer_id.to_string();
    self.lines("Kademlia RoutingUpdated").iter().any(|l| l.contains(&id))
  }
}

impl Drop for TestNode {
  fn drop(&mut self) {
    eillance_libp2p_node_stop(self.ptr);
    eillance_libp2p_node_free(self.ptr);
  }
}

const BOOTSTRAP: i32 = 0;
const CLIENT: i32 = 1;

fn free_port() -> u16 {
  let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
  listener.local_addr().unwrap().port()
}

/// A custom node, a node of the general network that dials it, and a client that uses both of them.
fn run_mixed_network(isolated: bool) -> (TestNode, TestNode, TestNode) {
  let (general_port, custom_port) = (free_port(), free_port());
  let general = TestNode::start(BOOTSTRAP, false, general_port);
  let custom = TestNode::start(BOOTSTRAP, isolated, custom_port);

  // The client has to be reachable through the general node before it meets the custom one.
  let client = TestNode::start(CLIENT, false, 0);
  client.add_bootstrap(general_port);
  client.wait_for("Node became relayed client");
  client.add_bootstrap(custom_port);
  let identified = format!("Identify received from {}", client.peer_id);
  custom.wait_for(&identified);
  assert!(
    custom.lines(&identified)[0].contains(&general.peer_id.to_string()),
    "no relayed address to filter"
  );

  general.add_bootstrap(custom_port);
  custom.wait_for(&format!("Identify received from {}", general.peer_id));
  std::thread::sleep(Duration::from_secs(3));
  (custom, general, client)
}

#[test]
fn isolated_node_serves_clients_but_stays_out_of_the_general_network() {
  let (custom, general, client) = run_mixed_network(true);

  assert!(custom.is_connected(&client));
  assert!(!custom.is_connected(&general));
  assert!(!custom.routes_through(&general));
}

#[test]
fn regular_node_joins_the_general_network() {
  let (custom, general, client) = run_mixed_network(false);

  assert!(custom.is_connected(&client));
  assert!(custom.is_connected(&general));
  assert!(custom.routes_through(&general));
}

#[test]
fn isolated_nodes_connect_to_each_other_when_both_are_configured() {
  let (port_a, port_b) = (free_port(), free_port());
  let a = TestNode::start(BOOTSTRAP, true, port_a);
  let b = TestNode::start(BOOTSTRAP, true, port_b);
  a.add_bootstrap(port_b);
  b.add_bootstrap(port_a);
  std::thread::sleep(Duration::from_secs(3));

  assert!(a.is_connected(&b));
  assert!(b.is_connected(&a));
}

#[test]
fn clients_of_an_isolated_node_find_each_other() {
  let port = free_port();
  let _node = TestNode::start(BOOTSTRAP, true, port);
  let provider = TestNode::start(CLIENT, false, 0);
  let seeker = TestNode::start(CLIENT, false, 0);
  provider.add_bootstrap(port);
  seeker.add_bootstrap(port);
  provider.wait_for("Kademlia bootstrap finished");
  seeker.wait_for("Kademlia bootstrap finished");

  let key = CString::new("ab".repeat(32)).unwrap();
  eillance_libp2p_node_start_providing(provider.ptr, key.as_ptr());
  provider.wait_for("Kademlia StartProviding progressed");
  eillance_libp2p_node_get_providers(seeker.ptr, key.as_ptr());

  let provider_hex = crate::utils::hex_encode(&crate::utils::peerid_to_pubkey(&provider.peer_id).unwrap());
  seeker.wait_for(&format!("Providers found: {provider_hex}"));
}

#[test]
fn isolated_node_is_still_isolated_after_a_crash() {
  let (sibling_port, custom_port) = (free_port(), free_port());
  let sibling = TestNode::start(BOOTSTRAP, true, sibling_port);
  let custom = TestNode::start(BOOTSTRAP, true, custom_port);
  sibling.add_bootstrap(custom_port);
  custom.add_bootstrap(sibling_port);
  custom.wait_for(&format!("Connection established with {}", sibling.peer_id));

  let node = unsafe { &*(custom.ptr as *const Node) };
  assert!(node.command_tx.as_ref().unwrap().send(Command::Crash).is_ok());
  custom.wait_for("libp2p event loop crashed");
  custom.log.lock().unwrap().clear();

  // The restarted node listens again and finds the node it was configured with, but still rejects any other.
  custom.wait_for("Listen Active");
  custom.wait_for(&format!("Connection established with {}", sibling.peer_id));
  let general = TestNode::start(BOOTSTRAP, false, free_port());
  general.add_bootstrap(custom_port);
  custom.wait_for(&format!("Isolated mode: disconnecting {}", general.peer_id));
  std::thread::sleep(Duration::from_secs(1));
  assert!(!custom.is_connected(&general));
  assert!(custom.is_connected(&sibling));
}
