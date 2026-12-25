use libp2p::PeerId;
use libp2p::kad::store::{MemoryStore, MemoryStoreConfig, RecordStore, Result};
use libp2p::kad::{ProviderRecord, Record, RecordKey};
use std::borrow::Cow;
use std::collections::HashSet;
use std::time::Instant;

/// Kademlia record store that can drop expired provider records published by other peers.
///
/// `MemoryStore` never removes those records on its own: libp2p-kad's periodic provider job only
/// walks the records *this* node provides. Expired records from other peers are hidden from
/// lookups but keep their slot. After `max_provided_keys` distinct keys have been seen,
/// a long-running node rejects every new ADD_PROVIDER, so peers that start providing after that
/// cannot be found. This wrapper remembers which keys hold provider records so
/// [`MercuryStore::purge_expired_providers`] can clean them up.
pub struct MercuryStore {
  inner: MemoryStore,
  provider_keys: HashSet<RecordKey>,
}

impl MercuryStore {
  pub fn new(local_id: PeerId, config: MemoryStoreConfig) -> Self {
    Self {
      inner: MemoryStore::with_config(local_id, config),
      provider_keys: HashSet::new(),
    }
  }

  /// Removes expired provider records and returns how many were dropped.
  pub fn purge_expired_providers(&mut self, now: Instant) -> usize {
    let mut removed = 0;
    let inner = &mut self.inner;
    self.provider_keys.retain(|key| {
      for record in inner.providers(key) {
        if record.is_expired(now) {
          inner.remove_provider(key, &record.provider);
          removed += 1;
        }
      }
      !inner.providers(key).is_empty()
    });
    removed
  }

  pub fn provider_key_count(&self) -> usize {
    self.provider_keys.len()
  }
}

impl RecordStore for MercuryStore {
  type RecordsIter<'a>
    = <MemoryStore as RecordStore>::RecordsIter<'a>
  where
    Self: 'a;
  type ProvidedIter<'a>
    = <MemoryStore as RecordStore>::ProvidedIter<'a>
  where
    Self: 'a;

  fn get(&self, k: &RecordKey) -> Option<Cow<'_, Record>> {
    self.inner.get(k)
  }

  fn put(&mut self, r: Record) -> Result<()> {
    self.inner.put(r)
  }

  fn remove(&mut self, k: &RecordKey) {
    self.inner.remove(k)
  }

  fn records(&self) -> Self::RecordsIter<'_> {
    self.inner.records()
  }

  fn add_provider(&mut self, record: ProviderRecord) -> Result<()> {
    let key = record.key.clone();
    self.inner.add_provider(record)?;
    self.provider_keys.insert(key);
    Ok(())
  }

  fn providers(&self, key: &RecordKey) -> Vec<ProviderRecord> {
    self.inner.providers(key)
  }

  fn provided(&self) -> Self::ProvidedIter<'_> {
    self.inner.provided()
  }

  fn remove_provider(&mut self, k: &RecordKey, p: &PeerId) {
    self.inner.remove_provider(k, p);
    if self.inner.providers(k).is_empty() {
      self.provider_keys.remove(k);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::time::Duration;

  fn record(key: &RecordKey, provider: PeerId, expires: Option<Instant>) -> ProviderRecord {
    let mut r = ProviderRecord::new(key.clone(), provider, Vec::new());
    r.expires = expires;
    r
  }

  #[test]
  fn purge_removes_only_expired_foreign_providers() {
    let local = PeerId::random();
    let mut store = MercuryStore::new(local, MemoryStoreConfig::default());
    let now = Instant::now();
    let past = now.checked_sub(Duration::from_secs(1)).unwrap();
    let future = now + Duration::from_secs(3600);

    let stale_key = RecordKey::new(&b"stale".to_vec());
    let live_key = RecordKey::new(&b"live".to_vec());
    let mixed_key = RecordKey::new(&b"mixed".to_vec());

    store
      .add_provider(record(&stale_key, PeerId::random(), Some(past)))
      .unwrap();
    store
      .add_provider(record(&live_key, PeerId::random(), Some(future)))
      .unwrap();
    store
      .add_provider(record(&mixed_key, PeerId::random(), Some(past)))
      .unwrap();
    store
      .add_provider(record(&mixed_key, PeerId::random(), Some(future)))
      .unwrap();
    assert_eq!(store.provider_key_count(), 3);

    assert_eq!(store.purge_expired_providers(now), 2);
    assert_eq!(store.provider_key_count(), 2);
    assert!(store.providers(&stale_key).is_empty());
    assert_eq!(store.providers(&live_key).len(), 1);
    assert_eq!(store.providers(&mixed_key).len(), 1);
  }

  #[test]
  fn purge_frees_slots_for_new_keys() {
    let local = PeerId::random();
    let config = MemoryStoreConfig {
      max_provided_keys: 2,
      ..Default::default()
    };
    let mut store = MercuryStore::new(local, config);
    let now = Instant::now();
    let past = now.checked_sub(Duration::from_secs(1)).unwrap();

    for name in [b"a", b"b"] {
      let key = RecordKey::new(&name.to_vec());
      store.add_provider(record(&key, PeerId::random(), Some(past))).unwrap();
    }
    let new_key = RecordKey::new(&b"c".to_vec());
    assert!(store.add_provider(record(&new_key, PeerId::random(), None)).is_err());

    store.purge_expired_providers(now);
    assert!(store.add_provider(record(&new_key, PeerId::random(), None)).is_ok());
  }
}
