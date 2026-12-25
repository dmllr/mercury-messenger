use std::ffi::CStr;
use std::os::raw::{c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::str::FromStr;

use tokio::runtime::Runtime;
use tokio::sync::mpsc;

use futures::FutureExt;
use libp2p::{Multiaddr, Swarm, SwarmBuilder, identity, noise, tcp, yamux};

use crate::behaviour::{MercuryBehaviour, build_behaviour};
use crate::event_loop::run_event_loop;
use crate::node::{Node, lock_setup};
use crate::types::{Callbacks, Command, NodeRole};
use crate::utils::{hex_decode, pubkey_to_peerid};

fn run_ffi<F, R>(f: F, default: R) -> R
where
  F: FnOnce() -> R + std::panic::UnwindSafe,
{
  match catch_unwind(f) {
    Ok(res) => res,
    Err(err) => {
      if let Some(s) = err.downcast_ref::<&str>() {
        eprintln!("Panic in libp2p FFI: {}", s);
      } else if let Some(s) = err.downcast_ref::<String>() {
        eprintln!("Panic in libp2p FFI: {}", s);
      } else {
        eprintln!("Panic in libp2p FFI: Unknown error type");
      }
      default
    }
  }
}

const RESTART_BASE_DELAY: std::time::Duration = std::time::Duration::from_secs(5);
const RESTART_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(300);
const RESTART_BACKOFF_RESET: std::time::Duration = std::time::Duration::from_secs(600);

/// Where the most recent panic happened. The payload caught by `catch_unwind` carries only the
/// message, so a hook records the location for the crash log.
static LAST_PANIC_LOCATION: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn install_panic_location_hook() {
  static ONCE: std::sync::Once = std::sync::Once::new();
  ONCE.call_once(|| {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
      if let Some(location) = info.location() {
        if let Ok(mut last) = LAST_PANIC_LOCATION.lock() {
          *last = Some(location.to_string());
        }
      }
      previous(info);
    }));
  });
}

fn take_panic_location() -> String {
  LAST_PANIC_LOCATION
    .lock()
    .ok()
    .and_then(|mut last| last.take())
    .unwrap_or_else(|| "unknown location".to_string())
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
  if let Some(s) = panic.downcast_ref::<&str>() {
    (*s).to_string()
  } else if let Some(s) = panic.downcast_ref::<String>() {
    s.clone()
  } else {
    "unknown panic payload".to_string()
  }
}

pub(crate) fn build_swarm(
  local_key: identity::Keypair,
  role: NodeRole,
  isolated: bool,
) -> Result<Swarm<MercuryBehaviour>, String> {
  let build_yamux = || {
    let mut cfg = yamux::Config::default();
    cfg.set_max_num_streams(2048);
    #[allow(deprecated)]
    cfg.set_receive_window_size(4 * 1024 * 1024);
    cfg
  };

  Ok(
    SwarmBuilder::with_existing_identity(local_key)
      .with_tokio()
      .with_tcp(tcp::Config::default(), noise::Config::new, build_yamux)
      .map_err(|e| format!("Failed to configure tcp transport: {:?}", e))?
      .with_relay_client(noise::Config::new, build_yamux)
      .map_err(|e| format!("Failed to configure relay client: {:?}", e))?
      .with_behaviour(|key, relay_client| build_behaviour(key, relay_client, role, isolated))
      .map_err(|e| format!("Failed to build swarm behaviour: {:?}", e))?
      .with_swarm_config(|c| c.with_idle_connection_timeout(std::time::Duration::from_secs(3600)))
      .build(),
  )
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_new(secret_key: *const u8, role_val: i32) -> *mut c_void {
  run_ffi(
    AssertUnwindSafe(|| {
      if secret_key.is_null() {
        eprintln!("Null secret_key passed to node_new");
        return std::ptr::null_mut();
      }
      let mut key_bytes = [0u8; 32];
      unsafe { std::ptr::copy_nonoverlapping(secret_key, key_bytes.as_mut_ptr(), 32) };

      let secret = match identity::ed25519::SecretKey::try_from_bytes(key_bytes) {
        Ok(s) => s,
        Err(e) => {
          eprintln!("Invalid ed25519 secret key: {:?}", e);
          return std::ptr::null_mut();
        }
      };
      let keypair = identity::Keypair::from(identity::ed25519::Keypair::from(secret));

      let rt = match Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
          eprintln!("Failed to create tokio runtime: {:?}", e);
          return std::ptr::null_mut();
        }
      };

      let node = Box::new(Node {
        runtime: rt,
        command_tx: None,
        keypair,
        role: NodeRole::from(role_val),
        isolated: false,
        callbacks: Callbacks::default(),
        turn_port: None,
        turn_port_range: None,
        setup: Default::default(),
      });
      Box::into_raw(node) as *mut c_void
    }),
    std::ptr::null_mut(),
  )
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_set_callbacks(
  ptr: *mut c_void,
  context: *mut c_void,
  on_connected: *const c_void,
  on_disconnected: *const c_void,
  on_message: *const c_void,
  on_log: *const c_void,
  on_turn_relays_discovered: *const c_void,
  on_turn_auth_result: *const c_void,
  on_network_stats: *const c_void,
  on_providers_discovered: *const c_void,
) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() {
        eprintln!("Null pointer passed to set_callbacks");
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      node.callbacks = Callbacks {
        context: context as usize,
        on_connected: on_connected as usize,
        on_disconnected: on_disconnected as usize,
        on_message: on_message as usize,
        on_log: on_log as usize,
        on_turn_relays_discovered: on_turn_relays_discovered as usize,
        on_turn_auth_result: on_turn_auth_result as usize,
        on_network_stats: on_network_stats as usize,
        on_providers_discovered: on_providers_discovered as usize,
      };
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_start_providing(ptr: *mut c_void, key_hex: *const c_char) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() || key_hex.is_null() {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if let Ok(hex_str) = unsafe { CStr::from_ptr(key_hex) }.to_str() {
        if let Ok(key_bytes) = hex_decode(hex_str) {
          if let Some(tx) = &node.command_tx {
            lock_setup(&node.setup).record_providing(key_bytes.clone());
            let _ = tx.send(Command::StartProviding(key_bytes));
          }
        }
      }
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_get_providers(ptr: *mut c_void, key_hex: *const c_char) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() || key_hex.is_null() {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if let Ok(hex_str) = unsafe { CStr::from_ptr(key_hex) }.to_str() {
        if let Ok(key_bytes) = hex_decode(hex_str) {
          if let Some(tx) = &node.command_tx {
            let _ = tx.send(Command::GetProviders(key_bytes));
          }
        }
      }
    }),
    (),
  );
}
#[no_mangle]
pub extern "C" fn eillance_libp2p_node_reconnect(ptr: *mut c_void) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if let Some(tx) = &node.command_tx {
        let _ = tx.send(Command::Reconnect);
      }
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_discover_turn_relays(ptr: *mut c_void) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if let Some(tx) = &node.command_tx {
        let _ = tx.send(Command::DiscoverTurnRelays);
      }
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_auth_turn_relay(ptr: *mut c_void, peer_id_hex: *const c_char) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() || peer_id_hex.is_null() {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if let Ok(hex_str) = unsafe { CStr::from_ptr(peer_id_hex) }.to_str() {
        if let Ok(peer_bytes) = hex_decode(hex_str) {
          if peer_bytes.len() == 32 {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&peer_bytes);
            if let Some(peer_id) = pubkey_to_peerid(&arr) {
              if let Some(tx) = &node.command_tx {
                let _ = tx.send(Command::AuthTurnRelay(peer_id));
              }
            }
          }
        }
      }
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_set_turn_eligibility(ptr: *mut c_void, eligible: bool) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      lock_setup(&node.setup).turn_eligible = Some(eligible);
      if let Some(tx) = &node.command_tx {
        let _ = tx.send(Command::SetTurnEligibility(eligible));
      }
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_set_turn_port(ptr: *mut c_void, port: u16) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() || port == 0 {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if node.turn_port_range.is_some() {
        eprintln!("Error: Cannot specify both exact TURN port and port range");
        return;
      }
      node.turn_port = Some(port);
      lock_setup(&node.setup).turn_port = Some(port);
      if let Some(tx) = &node.command_tx {
        let _ = tx.send(Command::SetTurnPort(port));
      }
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_set_turn_port_range(ptr: *mut c_void, min_port: u16, max_port: u16) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() || min_port == 0 || min_port > max_port {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if node.turn_port.is_some() {
        eprintln!("Error: Cannot specify both exact TURN port and port range");
        return;
      }
      node.turn_port_range = Some((min_port, max_port));
      lock_setup(&node.setup).turn_port_range = Some((min_port, max_port));
      if let Some(tx) = &node.command_tx {
        let _ = tx.send(Command::SetTurnPortRange(min_port, max_port));
      }
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_set_isolated(ptr: *mut c_void, isolated: bool) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if node.command_tx.is_some() {
        eprintln!("Error: Isolated mode must be set before the node is started");
        return;
      }
      node.isolated = isolated;
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_start(ptr: *mut c_void) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() {
        eprintln!("Null pointer passed to node_start");
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if node.command_tx.is_some() {
        eprintln!("Node already started");
        return;
      }

      let (tx, rx) = mpsc::unbounded_channel();
      node.command_tx = Some(tx.clone());
      let local_key = node.keypair.clone();
      let callbacks = node.callbacks.clone();
      let role = node.role;
      let isolated = node.isolated;
      let setup = node.setup.clone();
      install_panic_location_hook();

      node.runtime.spawn(async move {
        let mut rx = rx;
        let mut restarts: u32 = 0;
        loop {
          let swarm = match build_swarm(local_key.clone(), role, isolated) {
            Ok(swarm) => swarm,
            Err(e) => {
              crate::node_log!(&callbacks, 1, "{}", e);
              return;
            }
          };
          let (turn_port, turn_port_range) = {
            let setup = lock_setup(&setup);
            (setup.turn_port, setup.turn_port_range)
          };

          let started = std::time::Instant::now();
          let run = run_event_loop(
            swarm,
            &mut rx,
            tx.clone(),
            callbacks.clone(),
            role,
            turn_port,
            turn_port_range,
          );
          // A panic inside the event loop used to end this task silently: the process kept
          // running, but the swarm and its listeners were gone. Restart it instead.
          let Err(panic) = AssertUnwindSafe(run).catch_unwind().await else {
            break;
          };

          if started.elapsed() > RESTART_BACKOFF_RESET {
            restarts = 0;
          }
          let delay = RESTART_BASE_DELAY
            .saturating_mul(1 << restarts.min(6))
            .min(RESTART_MAX_DELAY);
          restarts = restarts.saturating_add(1);
          crate::node_log!(
            &callbacks,
            1,
            "libp2p event loop crashed at {}: {}. Restarting the node in {}s",
            take_panic_location(),
            panic_message(panic.as_ref()),
            delay.as_secs()
          );
          tokio::time::sleep(delay).await;

          let replay = lock_setup(&setup).replay();
          for cmd in replay {
            let _ = tx.send(cmd);
          }
        }
      });
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_stop(ptr: *mut c_void) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if let Some(tx) = node.command_tx.take() {
        let _ = tx.send(Command::Stop);
      }
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_free(ptr: *mut c_void) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() {
        return;
      }
      unsafe { drop(Box::from_raw(ptr as *mut Node)) };
    }),
    (),
  );
}

fn send_internal(ptr: *mut c_void, peer_id_hex: *const c_char, data: *const u8, len: usize, is_file: bool) -> bool {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() || peer_id_hex.is_null() || data.is_null() {
        return false;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if let Ok(hex_str) = unsafe { CStr::from_ptr(peer_id_hex) }.to_str() {
        if let Ok(peer_bytes) = hex_decode(hex_str) {
          if peer_bytes.len() == 32 {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&peer_bytes);
            if let Some(peer_id) = pubkey_to_peerid(&arr) {
              let payload = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
              if let Some(tx) = &node.command_tx {
                let cmd = if is_file {
                  Command::SendFile(peer_id, payload)
                } else {
                  Command::SendChat(peer_id, payload)
                };
                return tx.send(cmd).is_ok();
              }
            }
          }
        }
      }
      false
    }),
    false,
  )
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_send_chat(
  ptr: *mut c_void,
  peer_id_hex: *const c_char,
  data: *const u8,
  len: usize,
) -> bool {
  send_internal(ptr, peer_id_hex, data, len, false)
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_send_file(
  ptr: *mut c_void,
  peer_id_hex: *const c_char,
  data: *const u8,
  len: usize,
) -> bool {
  send_internal(ptr, peer_id_hex, data, len, true)
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_disconnect(ptr: *mut c_void, peer_id_hex: *const c_char) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() || peer_id_hex.is_null() {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if let Ok(hex_str) = unsafe { CStr::from_ptr(peer_id_hex) }.to_str() {
        if let Ok(peer_bytes) = hex_decode(hex_str) {
          if peer_bytes.len() == 32 {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&peer_bytes);
            if let Some(peer_id) = pubkey_to_peerid(&arr) {
              if let Some(tx) = &node.command_tx {
                let _ = tx.send(Command::Disconnect(peer_id));
              }
            }
          }
        }
      }
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_dial(ptr: *mut c_void, peer_id_hex: *const c_char) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() || peer_id_hex.is_null() {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if let Ok(hex_str) = unsafe { CStr::from_ptr(peer_id_hex) }.to_str() {
        if let Ok(peer_bytes) = hex_decode(hex_str) {
          if peer_bytes.len() == 32 {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&peer_bytes);
            if let Some(peer_id) = pubkey_to_peerid(&arr) {
              if let Some(tx) = &node.command_tx {
                let _ = tx.send(Command::Dial(peer_id));
              }
            }
          }
        }
      }
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_add_bootstrap_node(ptr: *mut c_void, multiaddr: *const c_char) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() || multiaddr.is_null() {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if let Ok(addr_str) = unsafe { CStr::from_ptr(multiaddr) }.to_str() {
        if let Ok(addr) = Multiaddr::from_str(addr_str) {
          if let Some(tx) = &node.command_tx {
            lock_setup(&node.setup).record_bootstrap(addr.clone());
            let _ = tx.send(Command::AddBootstrap(addr));
          }
        }
      }
    }),
    (),
  );
}

#[no_mangle]
pub extern "C" fn eillance_libp2p_node_listen(ptr: *mut c_void, multiaddr: *const c_char) {
  run_ffi(
    AssertUnwindSafe(|| {
      if ptr.is_null() || multiaddr.is_null() {
        return;
      }
      let node = unsafe { &mut *(ptr as *mut Node) };
      if let Ok(addr_str) = unsafe { CStr::from_ptr(multiaddr) }.to_str() {
        if let Ok(addr) = Multiaddr::from_str(addr_str) {
          if let Some(tx) = &node.command_tx {
            lock_setup(&node.setup).record_listen(addr.clone());
            let _ = tx.send(Command::Listen(addr));
          }
        }
      }
    }),
    (),
  );
}
