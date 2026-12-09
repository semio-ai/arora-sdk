//! A simple hashmap-backed [`DataStore`].
//!
//! The lean, dependency-free reference implementation of
//! [`arora_types::data::DataStore`]: a `HashMap` of path-keyed cells, std
//! channels for change subscriptions. Cheaply cloneable — clones share the same
//! storage, so the same blackboard can be handed to the HAL, the bridge, the
//! behavior tree, and the engine at once. Richer backends (e.g. arora-ecbs) can
//! implement the same trait.

mod namespaced;
pub use namespaced::NamespacedStore;

use std::collections::HashMap;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, RwLock, Weak};

use arora_types::data::{
    prefix_covers, DataError, DataStore, Key, KeyMeta, Slot, State, StateChange, Subscription,
};
use arora_types::value::Value;

/// One key's storage cell, shared so a [`Slot`] keeps a direct reference to it.
type Cell = Arc<RwLock<Option<Value>>>;

#[derive(Default)]
struct Inner {
    /// The cells, by key: hashed by `hashbrown`'s foldhash rather than std's
    /// SipHash, as a write looks each of its keys up (a robot's step writes
    /// hundreds). Private: nothing outside the store sees the map.
    cells: RwLock<hashbrown::HashMap<Key, Cell>>,
    /// What each key is, for the keys something has described. Kept beside the
    /// cells rather than in them: a key is describable before it holds a value,
    /// and clearing a value says nothing about what the key is.
    meta: RwLock<HashMap<Key, KeyMeta>>,
    /// What every key under a prefix is, until a key's own meta says otherwise.
    prefix_meta: RwLock<HashMap<String, KeyMeta>>,
    subscribers: Mutex<Vec<Subscriber>>,
}

/// Where a subscription's changes go, and which keys it asked for.
struct Subscriber {
    /// The subtree it is sent ([`prefix_covers`]).
    prefix: String,
    tx: Sender<StateChange>,
    /// Gone once the [`Subscription`] is dropped: a subscriber is pruned at
    /// the next change, whether or not the change is under its prefix.
    alive: Weak<()>,
}

impl Subscriber {
    /// What `change` holds of this subscriber's keys, cloned for it alone.
    fn part_of(&self, change: &StateChange) -> StateChange {
        let covered = |key: &Key| prefix_covers(&self.prefix, &key.path);
        // A change wholly under the prefix is cloned as it is, without
        // rebuilding its maps.
        if change.set.keys().chain(&change.unset).all(covered) {
            return change.clone();
        }
        StateChange {
            set: change
                .set
                .iter()
                .filter(|(key, _)| covered(key))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            unset: change
                .unset
                .iter()
                .filter(|key| covered(key))
                .cloned()
                .collect(),
        }
    }

    /// What `change` holds of this subscriber's keys, moved out of it: the
    /// last subscriber served takes the change rather than a copy.
    fn take_part(&self, mut change: StateChange) -> StateChange {
        let covered = |key: &Key| prefix_covers(&self.prefix, &key.path);
        change.set.retain(|key, _| covered(key));
        change.unset.retain(|key| covered(key));
        change
    }
}

impl Inner {
    /// Send each subscriber what a change holds of its keys, and nothing to one
    /// it holds none of; prune the subscribers whose subscription was dropped.
    fn notify(&self, change: StateChange) {
        if change.is_empty() {
            return;
        }
        let mut subs = self.subscribers.lock().unwrap();
        subs.retain(|sub| sub.alive.strong_count() != 0);
        // Every subscriber but the last is sent a copy of its part; the last
        // takes the change itself, so a store with one subscriber (a device's
        // runtime) copies no value to notify it.
        let mut change = Some(change);
        let last = subs.len().saturating_sub(1);
        let mut index = 0;
        subs.retain(|sub| {
            let part = if index == last {
                sub.take_part(change.take().expect("taken by the last subscriber only"))
            } else {
                sub.part_of(change.as_ref().expect("taken by the last subscriber only"))
            };
            index += 1;
            part.is_empty() || sub.tx.send(part).is_ok()
        });
    }
}

/// A simple hashmap-backed [`DataStore`]. Clone to share the same storage.
#[derive(Clone, Default)]
pub struct SimpleDataStore {
    inner: Arc<Inner>,
}

impl SimpleDataStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Get (or create) the storage cell for a key.
    fn cell(&self, key: &Key) -> Cell {
        if let Some(cell) = self.inner.cells.read().unwrap().get(key) {
            return cell.clone();
        }
        self.inner
            .cells
            .write()
            .unwrap()
            .entry(key.clone())
            .or_insert_with(|| Arc::new(RwLock::new(None)))
            .clone()
    }
}

impl DataStore for SimpleDataStore {
    fn read(&self, keys: &[Key]) -> Vec<Option<Value>> {
        let cells = self.inner.cells.read().unwrap();
        keys.iter()
            .map(|k| cells.get(k).and_then(|c| c.read().unwrap().clone()))
            .collect()
    }

    fn write(&self, changes: StateChange) -> Result<(), DataError> {
        // Observers see value CHANGES: a write that leaves a key at the value
        // it already holds is dropped from the notification (and an unset of an
        // absent key likewise). This is what keeps echo cycles damped — e.g. a
        // HAL that mirrors actuation back as state produces one change, not a
        // feedback loop. (`f32`/`f64` NaNs compare unequal, so NaN writes
        // always notify.)
        // The value is copied once, into its cell; the written change itself
        // becomes the notification.
        let mut effective = StateChange::new();
        for (key, value) in changes.set {
            let cell = self.cell(&key);
            let mut current = cell.write().unwrap();
            if *current != value {
                current.clone_from(&value);
                effective.set.insert(key, value);
            }
        }
        for key in changes.unset {
            // Keep the cell (so any outstanding Slot stays valid); clear its value.
            let cell = self.cell(&key);
            let mut current = cell.write().unwrap();
            if current.is_some() {
                *current = None;
                effective.unset.insert(key);
            }
        }
        if !effective.is_empty() {
            self.inner.notify(effective);
        }
        Ok(())
    }

    fn meta(&self, keys: &[Key]) -> Vec<Option<KeyMeta>> {
        let meta = self.inner.meta.read().unwrap();
        let prefixes = self.inner.prefix_meta.read().unwrap();
        keys.iter()
            .map(|key| {
                // The most specific statement: the key's own, else the deepest
                // subtree covering it.
                meta.get(key).cloned().or_else(|| {
                    prefixes
                        .iter()
                        .filter(|(prefix, _)| prefix_covers(prefix, &key.path))
                        .max_by_key(|(prefix, _)| prefix.len())
                        .map(|(_, meta)| meta.clone())
                })
            })
            .collect()
    }

    fn all_meta(&self) -> HashMap<Key, KeyMeta> {
        self.inner.meta.read().unwrap().clone()
    }

    fn set_meta(&self, meta: HashMap<Key, KeyMeta>) -> Result<(), DataError> {
        self.inner.meta.write().unwrap().extend(meta);
        Ok(())
    }

    fn set_prefix_meta(&self, meta: HashMap<String, KeyMeta>) -> Result<(), DataError> {
        self.inner.prefix_meta.write().unwrap().extend(meta);
        Ok(())
    }

    fn snapshot(&self) -> State {
        let cells = self.inner.cells.read().unwrap();
        let storage = cells
            .iter()
            .map(|(k, c)| (k.clone(), c.read().unwrap().clone()))
            .collect();
        State { storage }
    }

    fn slot(&self, key: &Key) -> Box<dyn Slot> {
        Box::new(SimpleSlot {
            cell: self.cell(key),
            key: key.clone(),
            inner: self.inner.clone(),
        })
    }

    fn clone_box(&self) -> Box<dyn DataStore> {
        Box::new(self.clone())
    }

    fn subscribe(&self) -> Subscription {
        self.subscribe_prefix("")
    }

    /// Keeps the subscriber's prefix and sends it the keys under it alone:
    /// each key of a change is cloned once per subscriber covering it, and a
    /// subscriber covering none of a change's keys is not sent the change.
    fn subscribe_prefix(&self, prefix: &str) -> Subscription {
        let (tx, rx) = channel();
        // The current state under `prefix`, as the subscription's first
        // change: whoever attaches sees everything the store holds there, then
        // stays current from what follows. Taken while holding the subscriber
        // list so a concurrent write lands either in this state or in a later
        // change, never in neither.
        let mut subscribers = self.inner.subscribers.lock().unwrap();
        let opening = StateChange {
            set: self
                .inner
                .cells
                .read()
                .unwrap()
                .iter()
                .filter(|(key, _)| prefix_covers(prefix, &key.path))
                .map(|(key, cell)| (key.clone(), cell.read().unwrap().clone()))
                .collect(),
            unset: Default::default(),
        };
        let _ = tx.send(opening);
        let alive = Arc::new(());
        subscribers.push(Subscriber {
            prefix: prefix.to_owned(),
            tx,
            alive: Arc::downgrade(&alive),
        });
        // The subscription holds `alive` and passes every change through as
        // it is: the store sends no empty change after the opening state, so
        // the translation's rule on empty changes withholds nothing.
        Subscription::new(rx).map(move |change| {
            let _alive = &alive;
            change
        })
    }
}

/// A direct handle to one key's cell — reads and writes hit the same storage as
/// the store's `read`/`write` for that key, without re-resolving the path.
struct SimpleSlot {
    cell: Cell,
    key: Key,
    inner: Arc<Inner>,
}

impl Slot for SimpleSlot {
    fn get(&self) -> Option<Value> {
        self.cell.read().unwrap().clone()
    }

    fn set(&self, value: Option<Value>) -> Result<(), DataError> {
        // Same change-only notification as `DataStore::write`: setting the
        // value the cell already holds is a no-op for observers.
        {
            let mut current = self.cell.write().unwrap();
            if *current == value {
                return Ok(());
            }
            *current = value.clone();
        }
        self.inner.notify(StateChange {
            set: HashMap::from([(self.key.clone(), value)]),
            unset: Default::default(),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_then_read() {
        let store = SimpleDataStore::new();
        store
            .write(StateChange::set("a/b", Value::Boolean(true)))
            .unwrap();
        assert_eq!(
            store.read(&[Key::from("a/b")]),
            vec![Some(Value::Boolean(true))]
        );
        assert_eq!(store.read(&[Key::from("missing")]), vec![None]);
    }

    #[test]
    fn slot_and_store_coincide() {
        let store = SimpleDataStore::new();
        let slot = store.slot(&Key::from("x"));
        // write through the slot, read through the store
        slot.set(Some(Value::Boolean(true))).unwrap();
        assert_eq!(
            store.read(&[Key::from("x")]),
            vec![Some(Value::Boolean(true))]
        );
        // write through the store, read through the slot (same cell)
        store
            .write(StateChange::set("x", Value::Boolean(false)))
            .unwrap();
        assert_eq!(slot.get(), Some(Value::Boolean(false)));
    }

    #[test]
    fn subscribe_delivers_changes_to_all() {
        let store = SimpleDataStore::new();
        let s1 = store.subscribe();
        let s2 = store.subscribe();
        s1.try_recv().expect("s1 opening state");
        s2.try_recv().expect("s2 opening state");
        store
            .write(StateChange::set("k", Value::Boolean(true)))
            .unwrap();
        assert!(s1.try_recv().expect("s1 change").contains(&Key::from("k")));
        assert!(s2.try_recv().expect("s2 change").contains(&Key::from("k")));
    }

    /// A subscription opens on everything the store already holds, so a
    /// subscriber never has to read a snapshot separately and race the
    /// changes that follow.
    #[test]
    fn subscribe_opens_on_the_current_state() {
        let store = SimpleDataStore::new();
        store
            .write(StateChange::set("already", Value::Boolean(true)))
            .unwrap();

        let sub = store.subscribe();
        let opening = sub.try_recv().expect("opening state");
        assert!(opening.contains(&Key::from("already")));

        store
            .write(StateChange::set("later", Value::Boolean(false)))
            .unwrap();
        assert!(sub
            .try_recv()
            .expect("change")
            .contains(&Key::from("later")));
    }

    /// A store's own subscription passes on what the store sent it as it is,
    /// so what it delivers is what was cloned for it: the keys under its
    /// prefix, on a segment boundary, and nothing of a change that holds none
    /// of them.
    #[test]
    fn a_prefixed_subscriber_is_sent_its_subtree_alone() {
        let store = SimpleDataStore::new();
        store
            .write(StateChange::from(vec![
                ("a", Value::Boolean(true)),
                ("a/x", Value::Boolean(true)),
                ("ab/x", Value::Boolean(true)),
                ("b/x", Value::Boolean(true)),
            ]))
            .unwrap();

        let sub = store.subscribe_prefix("a");
        assert_eq!(
            sub.try_recv(),
            Some(StateChange::from(vec![
                ("a", Value::Boolean(true)),
                ("a/x", Value::Boolean(true)),
            ])),
            "the opening state of the subtree alone"
        );

        store
            .write(StateChange::from(vec![
                ("a/x", Value::Boolean(false)),
                ("ab/x", Value::Boolean(false)),
                ("b/x", Value::Boolean(false)),
            ]))
            .unwrap();
        assert_eq!(
            sub.try_recv(),
            Some(StateChange::set("a/x", Value::Boolean(false))),
            "the part of the change under the prefix, under its full path"
        );

        store
            .write(StateChange::set("b/x", Value::Boolean(true)))
            .unwrap();
        store
            .slot(&Key::from("ab/x"))
            .set(Some(Value::Boolean(true)))
            .unwrap();
        assert_eq!(sub.try_recv(), None, "nothing is sent for other keys");

        store
            .write(StateChange {
                set: HashMap::new(),
                unset: [Key::from("a/x"), Key::from("b/x")].into_iter().collect(),
            })
            .unwrap();
        assert_eq!(
            sub.try_recv(),
            Some(StateChange {
                set: HashMap::new(),
                unset: [Key::from("a/x")].into_iter().collect(),
            }),
            "unsets are routed like sets"
        );
    }

    /// A dropped subscription is pruned at the next change, even one outside
    /// its prefix: a subtree nobody writes again does not keep it alive.
    #[test]
    fn a_dropped_subscriber_is_pruned_at_the_next_change() {
        let store = SimpleDataStore::new();
        let subscribers = || store.inner.subscribers.lock().unwrap().len();
        let a = store.subscribe_prefix("a");
        let b = store.subscribe_prefix("b");
        assert_eq!(subscribers(), 2);

        drop(a);
        assert_eq!(subscribers(), 2, "pruned on a change, not on drop");
        store
            .write(StateChange::set("b/x", Value::Boolean(true)))
            .unwrap();
        assert_eq!(subscribers(), 1, "pruned at a change outside its prefix");
        assert_eq!(
            b.try_iter().count(),
            2,
            "the opening state, then the change"
        );
    }

    #[test]
    fn slot_set_notifies_subscribers() {
        let store = SimpleDataStore::new();
        let sub = store.subscribe();
        sub.try_recv().expect("opening state");
        store
            .slot(&Key::from("y"))
            .set(Some(Value::Boolean(true)))
            .unwrap();
        assert!(sub.try_recv().expect("change").contains(&Key::from("y")));
    }

    #[test]
    fn meta_resolves_to_the_most_specific_statement() {
        let store = SimpleDataStore::new();
        let keys = [
            Key::from("face/mouth"),
            Key::from("face/eyes"),
            Key::from("faceplate"),
            Key::from("arora/time"),
        ];
        assert_eq!(
            store.meta(&keys),
            vec![None; 4],
            "nothing said: nothing known"
        );

        store
            .set_prefix_meta(HashMap::from([(
                "face".to_string(),
                KeyMeta::new().editable(),
            )]))
            .unwrap();
        store
            .set_meta(HashMap::from([(
                Key::from("face/eyes"),
                KeyMeta::new().described("the device steers these"),
            )]))
            .unwrap();
        let resolved = store.meta(&keys);
        assert!(
            resolved[0].as_ref().unwrap().editable,
            "under the open subtree"
        );
        assert!(
            !resolved[1].as_ref().unwrap().editable,
            "a key's own statement replaces the subtree's"
        );
        assert_eq!(resolved[2], None, "a prefix covers segments, not letters");
        assert_eq!(resolved[3], None);

        store
            .set_prefix_meta(HashMap::from([(String::new(), KeyMeta::new().editable())]))
            .unwrap();
        assert!(
            store.meta(&[Key::from("arora/time")])[0]
                .as_ref()
                .unwrap()
                .editable,
            "the empty prefix opens everything"
        );
    }

    #[test]
    fn snapshot_returns_all() {
        let store = SimpleDataStore::new();
        store
            .write(StateChange::set("a", Value::Boolean(true)))
            .unwrap();
        store
            .write(StateChange::set("b", Value::Boolean(false)))
            .unwrap();
        assert_eq!(store.snapshot().storage.len(), 2);
    }

    #[test]
    fn clones_share_storage() {
        let store = SimpleDataStore::new();
        let other = store.clone();
        store
            .write(StateChange::set("shared", Value::Boolean(true)))
            .unwrap();
        assert_eq!(
            other.read(&[Key::from("shared")]),
            vec![Some(Value::Boolean(true))]
        );
    }
}
