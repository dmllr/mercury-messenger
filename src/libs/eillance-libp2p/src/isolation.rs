use libp2p::core::Endpoint;
use libp2p::swarm::{
  ConnectionDenied, ConnectionId, FromSwarm, NetworkBehaviour, THandler, THandlerInEvent, THandlerOutEvent, ToSwarm,
  dummy,
};
use libp2p::{Multiaddr, PeerId, StreamProtocol, multiaddr::Protocol};
use std::collections::HashSet;
use std::convert::Infallible;
use std::task::{Context, Poll};

const MAX_REJECTED_PEERS: usize = 4096;

#[derive(Debug)]
pub struct IsolationDenied {
  peer: PeerId,
}

impl std::fmt::Display for IsolationDenied {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "peer {} is outside of this isolated network", self.peer)
  }
}

impl std::error::Error for IsolationDenied {}

/// Keeps a bootstrap node separate from every other Mercury network.
///
/// Skipping the default bootstrap nodes is not enough: they, or any other bootstrap node, may dial us, and clients
/// that use several networks report addresses relayed through foreign nodes. While enabled, this behaviour
/// - trusts only the bootstrap nodes this node was configured with (the only ones dialed without a known peer ID),
/// - denies dialing anyone else, except for clients that are already connected (AutoNAT dials them back),
/// - denies connections from peers that turned out to be foreign bootstrap nodes (see `reject`).
///
/// While disabled, it does nothing.
pub struct Behaviour {
  enabled: bool,
  local_peer_id: PeerId,
  trusted: HashSet<PeerId>,
  rejected: HashSet<PeerId>,
  connected: HashSet<PeerId>,
  configured_dials: HashSet<ConnectionId>,
}

impl Behaviour {
  pub fn new(local_peer_id: PeerId, enabled: bool) -> Self {
    Self {
      enabled,
      local_peer_id,
      trusted: HashSet::new(),
      rejected: HashSet::new(),
      connected: HashSet::new(),
      configured_dials: HashSet::new(),
    }
  }

  pub fn is_enabled(&self) -> bool {
    self.enabled
  }

  pub fn trust(&mut self, peer: PeerId) {
    self.rejected.remove(&peer);
    self.trusted.insert(peer);
  }

  /// Bootstrap nodes are the only DHT servers in the network, clients never announce the protocol.
  pub fn is_foreign_server(&self, peer: &PeerId, protocols: &[StreamProtocol]) -> bool {
    self.enabled && !self.trusted.contains(peer) && protocols.contains(&crate::behaviour::KAD_PROTOCOL)
  }

  pub fn reject(&mut self, peer: PeerId) {
    if self.rejected.len() >= MAX_REJECTED_PEERS {
      self.rejected.clear();
    }
    self.rejected.insert(peer);
  }

  /// Whether an address of `peer` may be stored and passed on to others: it must not lead through a foreign relay.
  pub fn allows_address(&self, peer: &PeerId, addr: &Multiaddr) -> bool {
    if !self.enabled {
      return true;
    }
    if self.rejected.contains(peer) {
      return false;
    }
    let mut relay = None;
    for protocol in addr.iter() {
      match protocol {
        Protocol::P2p(id) => relay = Some(id),
        Protocol::P2pCircuit => match relay {
          Some(id) if id == self.local_peer_id || self.trusted.contains(&id) => {}
          _ => return false,
        },
        _ => {}
      }
    }
    true
  }

  fn check_outbound(&self, peer: PeerId) -> Result<(), ConnectionDenied> {
    let is_client = self.connected.contains(&peer) && !self.rejected.contains(&peer);
    if !self.enabled || self.trusted.contains(&peer) || is_client {
      return Ok(());
    }
    Err(ConnectionDenied::new(IsolationDenied { peer }))
  }
}

impl NetworkBehaviour for Behaviour {
  type ConnectionHandler = dummy::ConnectionHandler;
  type ToSwarm = Infallible;

  fn handle_established_inbound_connection(
    &mut self,
    _: ConnectionId,
    peer: PeerId,
    _: &Multiaddr,
    _: &Multiaddr,
  ) -> Result<THandler<Self>, ConnectionDenied> {
    if self.rejected.contains(&peer) {
      return Err(ConnectionDenied::new(IsolationDenied { peer }));
    }
    Ok(dummy::ConnectionHandler)
  }

  fn handle_pending_outbound_connection(
    &mut self,
    connection_id: ConnectionId,
    peer: Option<PeerId>,
    _: &[Multiaddr],
    _: Endpoint,
  ) -> Result<Vec<Multiaddr>, ConnectionDenied> {
    match peer {
      Some(peer) => self.check_outbound(peer)?,
      None if self.enabled => {
        self.configured_dials.insert(connection_id);
      }
      None => {}
    }
    Ok(vec![])
  }

  fn handle_established_outbound_connection(
    &mut self,
    connection_id: ConnectionId,
    peer: PeerId,
    _: &Multiaddr,
    _: Endpoint,
  ) -> Result<THandler<Self>, ConnectionDenied> {
    if self.configured_dials.remove(&connection_id) {
      self.trust(peer);
    }
    self.check_outbound(peer)?;
    Ok(dummy::ConnectionHandler)
  }

  fn on_swarm_event(&mut self, event: FromSwarm) {
    if !self.enabled {
      return;
    }
    match event {
      FromSwarm::ConnectionEstablished(e) => {
        self.connected.insert(e.peer_id);
      }
      FromSwarm::ConnectionClosed(e) if e.remaining_established == 0 => {
        self.connected.remove(&e.peer_id);
      }
      FromSwarm::DialFailure(e) => {
        self.configured_dials.remove(&e.connection_id);
      }
      _ => {}
    }
  }

  fn on_connection_handler_event(&mut self, _: PeerId, _: ConnectionId, event: THandlerOutEvent<Self>) {
    match event {}
  }

  fn poll(&mut self, _: &mut Context<'_>) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
    Poll::Pending
  }
}
