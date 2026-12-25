use crate::behaviour::MercuryBehaviour;
use crate::types::{Callbacks, Command, NodeRole};
use crate::utils::{is_private_ip, is_routable_ip, resolve_multiaddr};
use futures::StreamExt;
use libp2p::{Multiaddr, PeerId, Swarm};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::time::Duration;
use tokio::sync::mpsc;

/// Addresses remembered per peer. Every inbound connection is seen from a new ephemeral port,
/// so without a cap a long-lived node collects one address per reconnect, forever.
const MAX_KNOWN_ADDRS_PER_PEER: usize = 16;

/// Stats ticks (15 s each) between maintenance passes: provider purge and routing-table prune.
/// The health line is written on the same schedule.
const MAINTENANCE_TICKS: u64 = 40;

/// Stats tick of the first health line, so a fresh node logs a baseline after a minute.
const FIRST_HEALTH_TICK: u64 = 4;

pub(crate) fn is_bootstrap_direct_ip(addr: &Multiaddr, bootstrap_addrs: &HashSet<Multiaddr>) -> bool {
  let has_circuit = addr
    .iter()
    .any(|p| matches!(p, libp2p::multiaddr::Protocol::P2pCircuit));
  if has_circuit {
    return false;
  }
  let a_ip = addr.iter().next();
  if a_ip.is_none() {
    return false;
  }
  for b_addr in bootstrap_addrs {
    if a_ip == b_addr.iter().next() {
      return true;
    }
  }
  false
}

pub struct EventLoopState {
  pub pending_dials: HashMap<PeerId, std::time::Instant>,
  pub known_addresses: HashMap<PeerId, HashSet<Multiaddr>>,
  pub explicit_bootstrap_peers: HashSet<PeerId>,
  pub explicit_bootstrap_urls: HashSet<Multiaddr>,
  pub active_relay_peers: HashMap<PeerId, Multiaddr>,
  pub bootstrap_addrs: HashSet<Multiaddr>,
  pub active_relay_listeners: HashMap<Multiaddr, libp2p::core::transport::ListenerId>,
  pub turn_auth: std::sync::Arc<crate::turn_server::TurnAuthenticator>,
  pub configured_turn_port: Option<u16>,
  pub configured_turn_port_range: Option<(u16, u16)>,
  pub turn_port: Option<u16>,
  /// Address of the embedded TURN server, see `update_public_ip`.
  pub public_ip: Option<IpAddr>,
  /// Whether AutoNAT confirmed `public_ip`, as opposed to a single peer having reported it.
  pub public_ip_confirmed: bool,
  pub public_port: Option<u16>,
  pub is_turn_eligible: bool,
  pub is_public: bool,
  pub turn_server_starting: bool,
  pub turn_server_handle: Option<crate::turn_server::TurnServerHandle>,
  pub tick_counter: u64,
  pub has_bootstrapped: bool,
  pub providing_keys: HashSet<Vec<u8>>,
  pub pending_provider_queries: HashMap<Vec<u8>, std::time::Instant>,
  /// Peers that advertised our Kademlia protocol via identify, i.e. nodes in server mode.
  pub dht_servers: HashSet<PeerId>,
  pub is_bootstrap: bool,
  pub started_at: std::time::Instant,
}

impl EventLoopState {
  pub fn new(
    role: NodeRole,
    callbacks: crate::types::Callbacks,
    turn_port: Option<u16>,
    turn_port_range: Option<(u16, u16)>,
  ) -> Self {
    Self {
      pending_dials: HashMap::new(),
      known_addresses: HashMap::new(),
      explicit_bootstrap_peers: HashSet::new(),
      explicit_bootstrap_urls: HashSet::new(),
      active_relay_peers: HashMap::new(),
      bootstrap_addrs: HashSet::new(),
      active_relay_listeners: HashMap::new(),
      turn_auth: std::sync::Arc::new(crate::turn_server::TurnAuthenticator::new(callbacks)),
      configured_turn_port: turn_port,
      configured_turn_port_range: turn_port_range,
      turn_port: None,
      public_ip: None,
      public_ip_confirmed: false,
      public_port: None,
      is_turn_eligible: matches!(role, NodeRole::BootstrapNode),
      is_public: false,
      turn_server_starting: false,
      turn_server_handle: None,
      tick_counter: 0,
      has_bootstrapped: false,
      providing_keys: HashSet::new(),
      pending_provider_queries: HashMap::new(),
      dht_servers: HashSet::new(),
      is_bootstrap: matches!(role, NodeRole::BootstrapNode),
      started_at: std::time::Instant::now(),
    }
  }

  /// One line with the counters that grow on a long-running node, so a log shows the trend
  /// leading up to a failure. Info level on bootstrap nodes, debug elsewhere.
  pub fn log_health(&self, swarm: &mut Swarm<MercuryBehaviour>, callbacks: &Callbacks) {
    let connected_peers = swarm.connected_peers().count();
    let bootstraps_connected = self
      .explicit_bootstrap_peers
      .iter()
      .filter(|p| swarm.is_connected(p))
      .count();
    let kademlia = &mut swarm.behaviour_mut().kademlia;
    let routing_entries: usize = kademlia.kbuckets().map(|b| b.num_entries()).sum();
    let provider_keys = kademlia.store_mut().provider_key_count();
    let turn_users = self.turn_auth.users.lock().map(|u| u.len()).unwrap_or(0);
    let (rss_mb, open_fds) = process_stats();
    let fmt_opt = |v: Option<u64>| v.map_or_else(|| "n/a".to_string(), |v| v.to_string());

    crate::node_log!(
      callbacks,
      if self.is_bootstrap { 3 } else { 4 },
      "Health: uptime={:.1}h peers={} bootstraps={}/{} routing_entries={} dht_servers={} provider_keys={} \
       known_addr_peers={} pending_dials={} pending_provider_queries={} relay_listeners={} turn={} turn_users={} \
       rss_mb={} open_fds={}",
      self.started_at.elapsed().as_secs_f64() / 3600.0,
      connected_peers,
      bootstraps_connected,
      self.explicit_bootstrap_urls.len(),
      routing_entries,
      self.dht_servers.len(),
      provider_keys,
      self.known_addresses.len(),
      self.pending_dials.len(),
      self.pending_provider_queries.len(),
      self.active_relay_listeners.len(),
      self.turn_port.map_or_else(|| "off".to_string(), |p| p.to_string()),
      turn_users,
      fmt_opt(rss_mb),
      fmt_opt(open_fds)
    );
  }

  /// Takes over the address that clients are told to use for relayed calls, if it is better than the current one.
  ///
  /// Peers only report the address they see, and may be wrong. So their reports count until AutoNAT, which had other
  /// peers dial us back, confirms an address. Until then, a public address is preferred to a private one.
  /// Returns whether the address changed.
  pub fn update_public_ip(&mut self, ip: IpAddr, confirmed: bool, callbacks: &Callbacks) -> bool {
    if !is_routable_ip(&ip) {
      crate::node_log!(callbacks, 5, "Ignoring unroutable public IP {}", ip);
      return false;
    }
    if let Some(current) = self.public_ip {
      let is_better = confirmed || (!self.public_ip_confirmed && is_private_ip(&current) && !is_private_ip(&ip));
      // The TURN server is bound to one address family.
      let has_server = self.turn_port.is_some() || self.turn_server_starting;
      if !is_better || (has_server && current.is_ipv6() != ip.is_ipv6()) {
        return false;
      }
    }
    let is_changed = self.public_ip != Some(ip);
    if let (Some(handle), true) = (&self.turn_server_handle, is_changed) {
      handle.set_relay_address(ip);
      crate::node_log!(callbacks, 3, "TURN server now uses public IP {}", ip);
    }
    self.public_ip = Some(ip);
    self.public_ip_confirmed = confirmed;
    is_changed
  }

  pub fn remember_address(&mut self, peer: PeerId, addr: Multiaddr) {
    let addrs = self.known_addresses.entry(peer).or_default();
    if addrs.contains(&addr) {
      return;
    }
    if addrs.len() >= MAX_KNOWN_ADDRS_PER_PEER {
      if let Some(victim) = addrs.iter().next().cloned() {
        addrs.remove(&victim);
      }
    }
    addrs.insert(addr);
  }

  /// Whether a peer belongs in the Kademlia routing table while disconnected.
  ///
  /// Clients run Kademlia in client mode: they never answer DHT requests. They are added to the
  /// routing table while connected so their current addresses can be looked up. Once they are gone,
  /// the entry only points at a dead NAT port. libp2p-kad marks such entries disconnected but never
  /// removes them. On a node that runs for weeks they pile up: FIND_NODE answers fill with dead
  /// peers, queries spend their whole timeout dialing them, and StartProviding times out before
  /// any record is stored, so peers can no longer find each other.
  pub fn keeps_routing_entry(&self, peer: &PeerId) -> bool {
    self.dht_servers.contains(peer)
      || self.explicit_bootstrap_peers.contains(peer)
      || self.pending_dials.contains_key(peer)
  }

  /// Drops a disconnected non-DHT peer from the Kademlia routing table.
  pub fn forget_routing_entry(&self, peer: &PeerId, swarm: &mut Swarm<MercuryBehaviour>) {
    if !swarm.is_connected(peer) && !self.keeps_routing_entry(peer) {
      swarm.behaviour_mut().kademlia.remove_peer(peer);
    }
  }

  /// Periodic cleanup of state that otherwise only grows on long-running nodes.
  pub fn run_maintenance(&mut self, swarm: &mut Swarm<MercuryBehaviour>, callbacks: &Callbacks) {
    let mut stale = Vec::new();
    for bucket in swarm.behaviour_mut().kademlia.kbuckets() {
      for entry in bucket.iter() {
        stale.push(*entry.node.key.preimage());
      }
    }
    stale.retain(|peer| !swarm.is_connected(peer) && !self.keeps_routing_entry(peer));
    for peer in &stale {
      swarm.behaviour_mut().kademlia.remove_peer(peer);
    }

    let store = swarm.behaviour_mut().kademlia.store_mut();
    let purged = store.purge_expired_providers(std::time::Instant::now());
    let provider_keys = store.provider_key_count();

    crate::node_log!(
      callbacks,
      4,
      "Maintenance: pruned {} stale routing entries, purged {} expired provider records ({} provider keys stored)",
      stale.len(),
      purged,
      provider_keys
    );
  }

  pub fn do_dial(&mut self, peer_val: PeerId, swarm: &mut Swarm<MercuryBehaviour>, callbacks: &Callbacks) {
    if !self.pending_dials.contains_key(&peer_val) {
      crate::node_log!(callbacks, 5, "Initiating DHT get_closest_peers for {}", peer_val);
      swarm.behaviour_mut().kademlia.get_closest_peers(peer_val);
      self.pending_dials.insert(peer_val, std::time::Instant::now());
    }

    let mut explicit_addrs = Vec::new();

    if !swarm.is_connected(&peer_val) {
      if let Some(addrs) = self.known_addresses.get(&peer_val) {
        for mut addr in addrs.clone() {
          let has_target_p2p = addr.iter().any(|p| {
            if let libp2p::multiaddr::Protocol::P2p(id) = p {
              id == peer_val
            } else {
              false
            }
          });
          if !has_target_p2p {
            addr.push(libp2p::multiaddr::Protocol::P2p(peer_val));
          }
          explicit_addrs.push(addr);
        }
      }

      for (_, relay_addr) in &self.active_relay_peers {
        let mut relayed = relay_addr.clone();
        relayed.push(libp2p::multiaddr::Protocol::P2pCircuit);
        relayed.push(libp2p::multiaddr::Protocol::P2p(peer_val));
        explicit_addrs.push(relayed);
      }

      for b_addr in &self.bootstrap_addrs {
        if b_addr.iter().any(|p| matches!(p, libp2p::multiaddr::Protocol::P2p(_))) {
          let mut relayed = b_addr.clone();
          relayed.push(libp2p::multiaddr::Protocol::P2pCircuit);
          relayed.push(libp2p::multiaddr::Protocol::P2p(peer_val));
          explicit_addrs.push(relayed);
        }
      }

      explicit_addrs.sort();
      explicit_addrs.dedup();
    }

    let opts = libp2p::swarm::dial_opts::DialOpts::peer_id(peer_val)
      .addresses(explicit_addrs)
      .condition(libp2p::swarm::dial_opts::PeerCondition::Disconnected)
      .build();

    match swarm.dial(opts) {
      Ok(_) => crate::node_log!(callbacks, 5, "Dial request submitted for {}", peer_val),
      Err(libp2p::swarm::DialError::NoAddresses) => {
        crate::node_log!(callbacks, 3, "DialError::NoAddresses for {}", peer_val);
      }
      Err(libp2p::swarm::DialError::DialPeerConditionFalse(_)) => {
        crate::node_log!(callbacks, 5, "DialError::DialPeerConditionFalse for {}", peer_val);
        if swarm.is_connected(&peer_val) {
          self.pending_dials.remove(&peer_val);
        }
      }
      Err(e) => {
        crate::node_log!(callbacks, 2, "Failed to dial peer {}: {:?}", peer_val, e);
      }
    }
  }
}

/// Resident memory (MB) and open file descriptors of this process, where the OS exposes them.
fn process_stats() -> (Option<u64>, Option<u64>) {
  #[cfg(any(target_os = "linux", target_os = "android"))]
  {
    let rss_mb = std::fs::read_to_string("/proc/self/status").ok().and_then(|status| {
      status
        .lines()
        .find(|line| line.starts_with("VmRSS:"))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| kb / 1024)
    });
    let open_fds = std::fs::read_dir("/proc/self/fd").ok().map(|dir| dir.count() as u64);
    (rss_mb, open_fds)
  }
  #[cfg(not(any(target_os = "linux", target_os = "android")))]
  {
    (None, None)
  }
}

pub async fn run_event_loop(
  mut swarm: Swarm<MercuryBehaviour>,
  rx: &mut mpsc::UnboundedReceiver<Command>,
  tx: mpsc::UnboundedSender<Command>,
  callbacks: Callbacks,
  role: NodeRole,
  turn_port: Option<u16>,
  turn_port_range: Option<(u16, u16)>,
) {
  let mut state = EventLoopState::new(role, callbacks.clone(), turn_port, turn_port_range);
  let mut keepalive_interval = tokio::time::interval(Duration::from_secs(60));
  let mut stats_interval = tokio::time::interval(Duration::from_secs(15));
  let mut provider_retry_interval = tokio::time::interval(Duration::from_secs(10));

  loop {
    tokio::select! {
        _ = keepalive_interval.tick() => {
            handle_keepalive(&mut state, &mut swarm, &callbacks);
        }
        _ = provider_retry_interval.tick() => {
            let now = std::time::Instant::now();
            state.pending_provider_queries.retain(|key_bytes, time| {
                if now.duration_since(*time).as_secs() >= 60 {
                    return false;
                }
                let mut arr = [0u8; 32];
                if key_bytes.len() == 32 {
                    arr.copy_from_slice(key_bytes);
                    if let Some(peer_id) = crate::utils::pubkey_to_peerid(&arr) {
                        if swarm.is_connected(&peer_id) {
                            return false;
                        }
                    }
                }
                true
            });
            for (key_bytes, _) in &state.pending_provider_queries {
                let key = libp2p::kad::RecordKey::new(key_bytes);
                let _ = swarm.behaviour_mut().kademlia.get_providers(key);
            }
        }
        _ = stats_interval.tick() => {
            let now = std::time::Instant::now();
            state.pending_dials.retain(|_, time| now.duration_since(*time).as_secs() < 120);

            if state.known_addresses.len() > 2000 {
                let mut to_remove = Vec::new();
                for (peer, _) in state.known_addresses.iter() {
                    if !state.explicit_bootstrap_peers.contains(peer) && !swarm.is_connected(peer) {
                        to_remove.push(*peer);
                    }
                    if to_remove.len() >= 500 {
                        break;
                    }
                }
                for peer in to_remove {
                    state.known_addresses.remove(&peer);
                }
            }

            let connected_peers = swarm.connected_peers().count();
            let mut bootstrap_connected = 0;
            for b in &state.explicit_bootstrap_peers {
                if swarm.is_connected(b) {
                    bootstrap_connected += 1;
                }
            }

            let mut role_str = "simple_node";
            if state.turn_port.is_some() {
                role_str = "turn_server";
            } else if !state.active_relay_listeners.is_empty() {
                role_str = "relayed_client";
            }
            let mut dht_peers = 0;
            for bucket in swarm.behaviour_mut().kademlia.kbuckets() {
                dht_peers += bucket.num_entries();
            }
            state.tick_counter = state.tick_counter.wrapping_add(1);

            if state.tick_counter % MAINTENANCE_TICKS == 0 {
                state.run_maintenance(&mut swarm, &callbacks);
            }
            if state.tick_counter % MAINTENANCE_TICKS == 0 || state.tick_counter == FIRST_HEALTH_TICK {
                state.log_health(&mut swarm, &callbacks);
            }

            if state.tick_counter % 240 == 0 || (bootstrap_connected < state.explicit_bootstrap_urls.len() && state.tick_counter % 4 == 0) {
                for addr in &state.explicit_bootstrap_urls {
                    let tx_clone = tx.clone();
                    let addr_clone = addr.clone();
                    tokio::spawn(async move {
                        if let Some(resolved) = resolve_multiaddr(addr_clone).await {
                            let _ = tx_clone.send(Command::AddBootstrapResolved(resolved));
                        }
                    });
                }
            }

            if state.tick_counter % 20 == 0 && state.has_bootstrapped {
                let _ = swarm.behaviour_mut().kademlia.bootstrap();
            }

            if state.tick_counter % 240 == 0 && state.has_bootstrapped {
                for key_bytes in &state.providing_keys {
                    let key = libp2p::kad::RecordKey::new(key_bytes);
                    let _ = swarm.behaviour_mut().kademlia.start_providing(key);
                }
            }
            crate::utils::notify_network_stats(&callbacks, connected_peers as i32, bootstrap_connected as i32, dht_peers as i32, role_str);
        }
        cmd = rx.recv() => {
            match cmd {
                Some(Command::Stop) | None => {
                    if let Some(handle) = state.turn_server_handle.take() {
                        let _ = handle.close_tx.send(());
                        crate::node_log!(callbacks, 3, "Node switches off a TURN server");
                    }
                    break;
                }
                Some(c) => handle_command(c, &mut state, &mut swarm, &tx, &callbacks),
            }
        }
        event = swarm.select_next_some() => {
            crate::swarm_events::handle_swarm_event(event, &mut state, &mut swarm, &tx, &callbacks, role);
        }
    }
  }
}

fn handle_keepalive(state: &mut EventLoopState, swarm: &mut Swarm<MercuryBehaviour>, callbacks: &Callbacks) {
  for b_addr in &state.bootstrap_addrs {
    let mut p2p_peer_id = None;
    for protocol in b_addr.iter() {
      if let libp2p::multiaddr::Protocol::P2p(peer_id) = protocol {
        p2p_peer_id = Some(peer_id);
      }
    }
    let should_dial = match p2p_peer_id {
      Some(peer_id) => !swarm.is_connected(&peer_id),
      None => true, // Missing PeerId suffix; dial anyway to attempt connection
    };
    if should_dial {
      crate::node_log!(
        callbacks,
        4,
        "Periodic check: Bootstrap node {:?} not connected, dialing...",
        b_addr
      );
      if let Err(e) = swarm.dial(b_addr.clone()) {
        crate::node_log!(callbacks, 2, "Failed to dial bootstrap node {:?}: {:?}", b_addr, e);
      }
    }
  }

  let mut to_listen = Vec::new();
  for (relay_peer_id, relay_addr) in &state.active_relay_peers {
    if swarm.is_connected(relay_peer_id) {
      let mut relay_listen_addr = relay_addr.clone();
      relay_listen_addr.push(libp2p::multiaddr::Protocol::P2pCircuit);
      if !state.active_relay_listeners.contains_key(&relay_listen_addr) {
        to_listen.push(relay_listen_addr);
      }
    }
  }

  for relay_listen_addr in to_listen {
    crate::node_log!(
      callbacks,
      4,
      "Periodic check: Re-establishing relay listener on {}",
      relay_listen_addr
    );
    match swarm.listen_on(relay_listen_addr.clone()) {
      Ok(id) => {
        state.active_relay_listeners.insert(relay_listen_addr, id);
      }
      Err(e) => {
        crate::node_log!(callbacks, 2, "Failed to re-listen on relay: {:?}", e);
      }
    }
  }
}

pub(crate) fn try_start_turn_server(
  state: &mut EventLoopState,
  tx: &mpsc::UnboundedSender<Command>,
  callbacks: &Callbacks,
) {
  if state.is_turn_eligible && state.is_public && state.turn_port.is_none() && !state.turn_server_starting {
    if let Some(public_ip) = state.public_ip {
      state.turn_server_starting = true;
      let turn_auth = state.turn_auth.clone();
      let tx_clone = tx.clone();
      let callbacks_clone = callbacks.clone();
      let custom_port = state.configured_turn_port;
      let custom_range = state.configured_turn_port_range;
      let fallback_port = state.public_port.unwrap_or(0);

      tokio::spawn(async move {
        match crate::turn_server::start_turn_server(public_ip, custom_port, custom_range, fallback_port, turn_auth)
          .await
        {
          Ok((port, handle)) => {
            let _ = tx_clone.send(Command::TurnServerStarted { port, handle });
          }
          Err(e) => {
            crate::node_log!(&callbacks_clone, 2, "Failed to start embedded TURN server: {}", e);
            let _ = tx_clone.send(Command::TurnServerFailed);
          }
        }
      });
    }
  }
}

pub(crate) fn handle_command(
  cmd: Command,
  state: &mut EventLoopState,
  swarm: &mut Swarm<MercuryBehaviour>,
  tx: &mpsc::UnboundedSender<Command>,
  callbacks: &Callbacks,
) {
  match cmd {
    Command::Dial(peer_id) => {
      crate::node_log!(callbacks, 5, "Dial command received for {}", peer_id);
      state.do_dial(peer_id, swarm, callbacks);
    }
    Command::AddBootstrap(addr) => {
      state.explicit_bootstrap_urls.insert(addr.clone());
      let tx_clone = tx.clone();
      tokio::spawn(async move {
        if let Some(resolved) = resolve_multiaddr(addr.clone()).await {
          let _ = tx_clone.send(Command::AddBootstrapResolved(resolved));
        }
      });
    }
    Command::AddBootstrapResolved(addr) => {
      let mut is_already_known = false;
      let addr_without_p2p: Vec<_> = addr
        .iter()
        .filter(|p| !matches!(p, libp2p::multiaddr::Protocol::P2p(_)))
        .collect();
      for b in &state.bootstrap_addrs {
        let b_without_p2p: Vec<_> = b
          .iter()
          .filter(|p| !matches!(p, libp2p::multiaddr::Protocol::P2p(_)))
          .collect();
        if b_without_p2p == addr_without_p2p {
          is_already_known = true;
          break;
        }
      }

      if !is_already_known {
        state.bootstrap_addrs.insert(addr.clone());
        let mut p2p_peer_id = None;
        for protocol in addr.iter() {
          if let libp2p::multiaddr::Protocol::P2p(peer_id) = protocol {
            p2p_peer_id = Some(peer_id);
          }
        }
        if let Some(peer_id) = p2p_peer_id {
          swarm.behaviour_mut().isolation.trust(peer_id);
          state.explicit_bootstrap_peers.insert(peer_id);
          state.remember_address(peer_id, addr.clone());
          swarm.behaviour_mut().kademlia.add_address(&peer_id, addr.clone());
        }
        if let Err(e) = swarm.dial(addr.clone()) {
          crate::node_log!(callbacks, 1, "Failed to dial bootstrap node {}: {:?}", addr, e);
        }
      }
    }
    Command::Listen(addr) => {
      if !state.active_relay_listeners.contains_key(&addr) {
        match swarm.listen_on(addr.clone()) {
          Ok(id) => {
            state.active_relay_listeners.insert(addr.clone(), id);
            crate::node_log!(callbacks, 3, "Listening on relay: {}", addr);
          }
          Err(e) => {
            crate::node_log!(callbacks, 1, "Failed to listen on {}: {:?}", addr, e);
          }
        }
      }
    }
    Command::SendChat(peer_id, data) => {
      swarm.behaviour_mut().chat.send_request(&peer_id, data);
    }
    Command::SendFile(peer_id, data) => {
      swarm.behaviour_mut().file.send_request(&peer_id, data);
    }
    Command::Disconnect(peer_id) => {
      if state.explicit_bootstrap_peers.contains(&peer_id) {
        crate::node_log!(
          callbacks,
          5,
          "Ignoring disconnect command for bootstrap node {}",
          peer_id
        );
        return;
      }
      crate::node_log!(callbacks, 5, "Disconnect command received for {}", peer_id);
      let _ = swarm.disconnect_peer_id(peer_id);
      state.pending_dials.remove(&peer_id);
    }
    Command::Reconnect => {
      crate::node_log!(callbacks, 3, "Reconnect command received. Disconnecting all peers.");
      let peers: Vec<PeerId> = swarm.connected_peers().copied().collect();
      for peer in peers {
        let _ = swarm.disconnect_peer_id(peer);
      }
      let mut to_remove = Vec::new();
      for bucket in swarm.behaviour_mut().kademlia.kbuckets() {
        for entry in bucket.iter() {
          to_remove.push(entry.node.key.preimage().clone());
        }
      }
      for peer in to_remove {
        swarm.behaviour_mut().kademlia.remove_peer(&peer);
      }
      state.pending_dials.clear();
      state.pending_provider_queries.clear();
      state.active_relay_listeners.clear();
      state.active_relay_peers.clear();
      state.bootstrap_addrs.clear();
      state.explicit_bootstrap_peers.clear();
      state.explicit_bootstrap_urls.clear();
      state.known_addresses.clear();
      state.public_ip = None;
      state.public_ip_confirmed = false;
      state.public_port = None;
      state.is_public = false;
      state.has_bootstrapped = false;
      if let Some(handle) = state.turn_server_handle.take() {
        let _ = handle.close_tx.send(());
        crate::node_log!(callbacks, 3, "Node switches off a TURN server (network change)");
      }
      let key_bytes = b"mercury/turn_relays".to_vec();
      state.providing_keys.remove(&key_bytes);
      state.turn_port = None;
      swarm
        .behaviour_mut()
        .kademlia
        .stop_providing(&libp2p::kad::RecordKey::new(&"mercury/turn_relays"));
    }
    Command::TurnServerFailed => state.turn_server_starting = false,
    Command::TurnServerStarted { port, handle } => {
      state.turn_server_starting = false;
      // The address may have changed while the server was starting, or the server may not be wanted anymore.
      let public_ip = match state.public_ip {
        Some(ip) if state.is_turn_eligible && state.is_public => ip,
        _ => {
          let _ = handle.close_tx.send(());
          return;
        }
      };
      handle.set_relay_address(public_ip);
      state.turn_port = Some(port);
      state.turn_server_handle = Some(handle);

      crate::node_log!(callbacks, 3, "Node starts a TURN server on {}:{}", public_ip, port);

      let record_key = libp2p::kad::RecordKey::new(&"mercury/turn_relays");
      state.providing_keys.insert(b"mercury/turn_relays".to_vec());

      if let Err(e) = swarm.behaviour_mut().kademlia.start_providing(record_key) {
        crate::node_log!(callbacks, 2, "Failed to start providing TURN relay record: {:?}", e);
      } else {
        crate::node_log!(callbacks, 3, "Announcing as TURN relay to DHT on port {}", port);
      }
    }
    Command::DiscoverTurnRelays => {
      let key = libp2p::kad::RecordKey::new(&"mercury/turn_relays");
      swarm.behaviour_mut().kademlia.get_providers(key);
      crate::node_log!(callbacks, 5, "Discovering TURN relays...");
    }
    Command::AuthTurnRelay(peer_id) => {
      let req = crate::types::TurnAuthRequest { dummy: 0 };
      let _ = swarm.behaviour_mut().turn_auth.send_request(&peer_id, req);
      crate::node_log!(callbacks, 5, "Authenticating TURN relay {}...", peer_id);
    }
    Command::SetTurnEligibility(eligible) => {
      state.is_turn_eligible = eligible;
      if eligible {
        try_start_turn_server(state, tx, callbacks);
      } else {
        if let Some(handle) = state.turn_server_handle.take() {
          let _ = handle.close_tx.send(());
          crate::node_log!(callbacks, 3, "Node switches off a TURN server");
        }
        state.turn_port = None;
        let key_bytes = b"mercury/turn_relays".to_vec();
        state.providing_keys.remove(&key_bytes);
        swarm
          .behaviour_mut()
          .kademlia
          .stop_providing(&libp2p::kad::RecordKey::new(&"mercury/turn_relays"));
      }
    }
    Command::SetTurnPort(port) => {
      if state.configured_turn_port_range.is_some() {
        crate::node_log!(callbacks, 1, "Error: Both TURN exact port and port range specified");
        return;
      }
      state.configured_turn_port = Some(port);
      if state.is_turn_eligible {
        try_start_turn_server(state, tx, callbacks);
      }
    }
    Command::SetTurnPortRange(min_port, max_port) => {
      if state.configured_turn_port.is_some() {
        crate::node_log!(callbacks, 1, "Error: Both TURN exact port and port range specified");
        return;
      }
      state.configured_turn_port_range = Some((min_port, max_port));
      if state.is_turn_eligible {
        try_start_turn_server(state, tx, callbacks);
      }
    }
    Command::StartProviding(key_bytes) => {
      state.providing_keys.insert(key_bytes.clone());
      let key = libp2p::kad::RecordKey::new(&key_bytes);
      if let Err(e) = swarm.behaviour_mut().kademlia.start_providing(key) {
        crate::node_log!(callbacks, 2, "Failed to start providing custom DHT key: {:?}", e);
      }
    }
    Command::GetProviders(key_bytes) => {
      state
        .pending_provider_queries
        .insert(key_bytes.clone(), std::time::Instant::now());
      let key = libp2p::kad::RecordKey::new(&key_bytes);
      swarm.behaviour_mut().kademlia.get_providers(key);
    }
    #[cfg(test)]
    Command::Crash => panic!("crash requested by a test"),
    _ => {}
  }
}
