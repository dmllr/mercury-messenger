use crate::types::{Callbacks, Command, NodeRole};
use libp2p::{Multiaddr, identity};
use std::sync::{Arc, Mutex};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

pub struct Node {
  pub runtime: Runtime,
  pub command_tx: Option<mpsc::UnboundedSender<Command>>,
  pub keypair: identity::Keypair,
  pub role: NodeRole,
  pub isolated: bool,
  pub callbacks: Callbacks,
  pub turn_port: Option<u16>,
  pub turn_port_range: Option<(u16, u16)>,
  pub setup: Arc<Mutex<SetupLog>>,
}

/// Configuration the embedding application gave the node, kept so a node whose event loop
/// crashed can be rebuilt in the same state instead of sitting dead in a live process.
#[derive(Default)]
pub struct SetupLog {
  pub listen: Vec<Multiaddr>,
  pub bootstrap: Vec<Multiaddr>,
  pub providing: Vec<Vec<u8>>,
  pub turn_eligible: Option<bool>,
  pub turn_port: Option<u16>,
  pub turn_port_range: Option<(u16, u16)>,
}

impl SetupLog {
  pub fn record_listen(&mut self, addr: Multiaddr) {
    push_unique(&mut self.listen, addr);
  }

  pub fn record_bootstrap(&mut self, addr: Multiaddr) {
    push_unique(&mut self.bootstrap, addr);
  }

  pub fn record_providing(&mut self, key: Vec<u8>) {
    push_unique(&mut self.providing, key);
  }

  /// Commands that bring a fresh event loop back to the recorded configuration.
  pub fn replay(&self) -> Vec<Command> {
    let mut cmds = Vec::new();
    if let Some(eligible) = self.turn_eligible {
      cmds.push(Command::SetTurnEligibility(eligible));
    }
    cmds.extend(self.listen.iter().cloned().map(Command::Listen));
    cmds.extend(self.bootstrap.iter().cloned().map(Command::AddBootstrap));
    cmds.extend(self.providing.iter().cloned().map(Command::StartProviding));
    cmds
  }
}

fn push_unique<T: PartialEq>(items: &mut Vec<T>, item: T) {
  if !items.contains(&item) {
    items.push(item);
  }
}

pub fn lock_setup(setup: &Mutex<SetupLog>) -> std::sync::MutexGuard<'_, SetupLog> {
  setup.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
