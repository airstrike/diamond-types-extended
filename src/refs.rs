//! Read-only reference types for Diamond Types Extended CRDTs.
//!
//! These types provide read-only access to CRDT data without requiring
//! an agent or transaction.



use std::collections::BTreeSet;

use crate::branch::btree_range_for_crdt;
use crate::value::{Conflicted, Contribution, CrdtId, Value};
use crate::{OpLog, Primitive, RegisterValue, RemoteVersion, ROOT_CRDT_ID, LV, ValPair};

#[cfg(test)]
thread_local! {
    static PREFIX_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Read-only reference to a Map CRDT.
///
/// Maps are key-value containers where each key maps to an LWW Register.
/// Values can be primitives or references to nested CRDTs.
pub struct MapRef<'a> {
    oplog: &'a OpLog,
    crdt_id: LV,
}

impl<'a> MapRef<'a> {
    pub(crate) fn new(oplog: &'a OpLog, crdt_id: LV) -> Self {
        Self { oplog, crdt_id }
    }

    /// Get the CRDT ID for this map.
    pub fn id(&self) -> CrdtId {
        CrdtId(self.crdt_id)
    }

    /// Check if this is the root map.
    pub fn is_root(&self) -> bool {
        self.crdt_id == ROOT_CRDT_ID
    }

    /// Get a value by key.
    ///
    /// Returns the "winning" value according to LWW semantics.
    /// Use `get_conflicted` if you need to see concurrent conflicts.
    pub fn get(&self, key: &str) -> Option<Value> {
        let info = self.oplog.map_keys.get(&(self.crdt_id, key.into()))?;
        let state = self.oplog.get_state_for_register(info);
        Some(state.value.into())
    }

    /// Get a value by key with conflict information.
    ///
    /// If there are concurrent writes to this key, the conflicts are included.
    pub fn get_conflicted(&self, key: &str) -> Option<Conflicted<Value>> {
        let info = self.oplog.map_keys.get(&(self.crdt_id, key.into()))?;
        let state = self.oplog.get_state_for_register(info);
        Some(Conflicted {
            value: state.value.into(),
            conflicts: state.conflicts_with.into_iter().map(|rv| rv.into()).collect(),
        })
    }

    /// Read the winner and all concurrent alternatives, with their original
    /// writer UUIDs and sequences. Conflicts follow descending tie-break order.
    pub fn contributions(&self, key: &str) -> Option<Conflicted<Contribution>> {
        self.contributions_excluding(key, &[])
    }

    /// All writes to this map's register after the portable causal cut, including
    /// equal values, superseded writes, and concurrent alternatives. Writes follow
    /// causal application order. The order of concurrent writes is replica-local.
    ///
    /// An empty cut starts at the root. An unknown head returns an error even
    /// when the key is absent. Duplicate and ancestral heads are accepted.
    pub fn contributions_since(
        &self,
        key: &str,
        prior: &[RemoteVersion],
    ) -> Result<Vec<Contribution>, crate::ParseError> {
        let cg = &self.oplog.cg;
        let prior = cg.resolve_heads(prior)?;
        let Some(register) = self.oplog.map_keys.get(&(self.crdt_id, key.into())) else {
            return Ok(Vec::new());
        };
        let mut writes = Vec::new();
        for range in cg.diff_since(prior.as_ref()) {
            writes.extend(register.writes_in(range).map(|write| Contribution {
                version: cg.agent_assignment.local_to_remote_version(write.0),
                value: RegisterValue::from(write).into(),
            }));
        }
        Ok(writes)
    }

    /// Read the original write of this register, including a superseded
    /// value. Returns `None` if the writer/sequence is unknown or belongs to
    /// another map, key, or operation.
    pub fn contribution_at(&self, key: &str, version: RemoteVersion) -> Option<Contribution> {
        let register = self.oplog.map_keys.get(&(self.crdt_id, key.into()))?;
        let local = self.oplog.cg.agent_assignment.try_remote_to_local_version(version).ok()?;
        let index = register.ops.binary_search_by_key(&local, |(write, _)| *write).ok()?;
        Some(Contribution {
            version,
            value: RegisterValue::from(&register.ops[index]).into(),
        })
    }

    /// The last write to `key` by `at`'s writer in the causal history ending
    /// at `at` (inclusive). A write by another author does not supersede it.
    /// Returns `None` for an unknown version or if that author had no such write.
    ///
    /// Binary-searches this register's writes at the cut, then scans back over
    /// any intervening foreign or concurrent writes. A single-writer register
    /// normally needs just the last candidate.
    pub fn last_authored_at(&self, key: &str, at: RemoteVersion) -> Option<Contribution> {
        let register = self.oplog.map_keys.get(&(self.crdt_id, key.into()))?;
        let cg = &self.oplog.cg;
        let cut = cg.agent_assignment.try_remote_to_local_version(at).ok()?;
        let end = register.ops.partition_point(|(lv, _)| *lv <= cut);
        register.ops[..end].iter().rev().find_map(|write| {
            let version = cg.agent_assignment.local_to_remote_version(write.0);
            (version.0 == at.0 && cg.graph.frontier_contains_version(&[cut], write.0)).then(|| {
                Contribution {
                    version,
                    value: RegisterValue::from(write).into(),
                }
            })
        })
    }

    /// Resolve a register as if the listed writes had been retracted. An
    /// excluded write can reveal a causally earlier write. An unknown ID has
    /// no effect until its write arrives. Returns `None` if no write remains.
    ///
    /// This only reads the register. A caller implementing undo can replicate
    /// the exclusion separately, and remove it on redo. Re-evaluate this read
    /// when the register or the set of excluded IDs changes.
    pub fn contributions_excluding(
        &self,
        key: &str,
        excluded: &[RemoteVersion],
    ) -> Option<Conflicted<Contribution>> {
        let register = self.oplog.map_keys.get(&(self.crdt_id, key.into()))?;
        let agents = &self.oplog.cg.agent_assignment;
        let excluded: BTreeSet<_> = excluded.iter()
            .filter_map(|&version| agents.try_remote_to_local_version(version).ok())
            .collect();
        if excluded.is_empty() || register.supremum.iter().all(|&idx| !excluded.contains(&register.ops[idx].0)) {
            return self.rank_contributions(register.supremum.iter().map(|&idx| &register.ops[idx]));
        }
        let remaining = register.ops.iter().map(|(version, _)| *version)
            .filter(|version| !excluded.contains(version))
            .collect::<Vec<_>>();
        let maxima = self.oplog.cg.graph.find_dominators(&remaining);
        let mut maxima = maxima.iter().copied().peekable();
        self.rank_contributions(register.ops.iter().filter(|(version, _)| maxima.next_if_eq(version).is_some()))
    }

    fn rank_contributions<'b>(
        &self,
        writes: impl Iterator<Item = &'b ValPair>,
    ) -> Option<Conflicted<Contribution>> {
        let agents = &self.oplog.cg.agent_assignment;
        let mut writes: Vec<_> = writes.collect();
        writes.sort_unstable_by(|a, b| agents.tie_break_versions(b.0, a.0));
        let mut ranked = writes.into_iter().map(|write| Contribution {
            version: agents.local_to_remote_version(write.0),
            value: RegisterValue::from(write).into(),
        });
        Some(Conflicted { value: ranked.next()?, conflicts: ranked.collect() })
    }

    /// Check if a key exists.
    pub fn contains_key(&self, key: &str) -> bool {
        self.oplog.map_keys.contains_key(&(self.crdt_id, key.into()))
    }

    /// Get all keys in this map.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        btree_range_for_crdt(&self.oplog.map_keys, self.crdt_id)
            .map(|((_, key), _)| key.as_str())
    }

    /// Visits the matching keys in order, starting at the first possible match.
    /// An empty prefix selects every key in this map.
    pub fn keys_with_prefix<'b>(&'b self, prefix: &'b str) -> impl Iterator<Item = &'b str> {
        let entries = self.oplog.map_keys.range((self.crdt_id, prefix.into())..);
        #[cfg(test)]
        let entries = entries.inspect(|_| PREFIX_VISITS.set(PREFIX_VISITS.get() + 1));
        entries
            .take_while(move |((map, key), _)| *map == self.crdt_id && key.starts_with(prefix))
            .map(|((_, key), _)| key.as_str())
    }

    /// Get the number of keys.
    pub fn len(&self) -> usize {
        btree_range_for_crdt(&self.oplog.map_keys, self.crdt_id).count()
    }

    /// Check if the map is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Get a nested map by key.
    pub fn get_map(&self, key: &str) -> Option<MapRef<'a>> {
        let value = self.get(key)?;
        match value {
            Value::Map(id) => Some(MapRef::new(self.oplog, id.0)),
            _ => None,
        }
    }

    /// Get a nested text CRDT by key.
    pub fn get_text(&self, key: &str) -> Option<TextRef<'a>> {
        let value = self.get(key)?;
        match value {
            Value::Text(id) => Some(TextRef::new(self.oplog, id.0)),
            _ => None,
        }
    }

    /// Get a nested set CRDT by key.
    pub fn get_set(&self, key: &str) -> Option<SetRef<'a>> {
        let value = self.get(key)?;
        match value {
            Value::Set(id) => Some(SetRef::new(self.oplog, id.0)),
            _ => None,
        }
    }

    /// Get a nested register CRDT by key.
    pub fn get_register(&self, key: &str) -> Option<RegisterRef<'a>> {
        let value = self.get(key)?;
        match value {
            Value::Register(id) => Some(RegisterRef::new(self.oplog, id.0)),
            _ => None,
        }
    }

    /// Iterate over all entries.
    pub fn iter(&self) -> impl Iterator<Item = (&str, Value)> + 'a {
        btree_range_for_crdt(&self.oplog.map_keys, self.crdt_id)
            .map(|((_, key), info)| {
                let state = self.oplog.get_state_for_register(info);
                (key.as_str(), state.value.into())
            })
    }

    /// Collect keys as owned Strings (avoids borrow-checker friction in FFI/WASM).
    pub fn keys_owned(&self) -> Vec<String> {
        self.keys().map(|s| s.to_string()).collect()
    }

    /// Collect entries as owned pairs (avoids borrow-checker friction in FFI/WASM).
    pub fn entries_owned(&self) -> Vec<(String, Value)> {
        self.iter().map(|(k, v)| (k.to_string(), v)).collect()
    }
}

/// Read-only reference to a Text CRDT.
///
/// Text is a sequence CRDT optimized for collaborative text editing.
/// For large documents, prefer `slice()` or `chars()` over `content()` to avoid
/// allocating the entire string.
pub struct TextRef<'a> {
    oplog: &'a OpLog,
    crdt_id: LV,
}

impl<'a> TextRef<'a> {
    pub(crate) fn new(oplog: &'a OpLog, crdt_id: LV) -> Self {
        Self { oplog, crdt_id }
    }

    /// Get the CRDT ID for this text.
    pub fn id(&self) -> CrdtId {
        CrdtId(self.crdt_id)
    }

    /// Get the full text content as a String.
    ///
    /// For large documents, consider using `slice()` or `chars()` instead
    /// to avoid allocating the entire string.
    pub fn content(&self) -> String {
        self.oplog.checkout_text(self.crdt_id).to_string()
    }

    /// Visible Unicode scalars in sequence order, each named by its original
    /// insertion. The IDs survive concurrent edits and serialization across replicas.
    pub fn identified_chars(&self) -> Vec<(crate::RemoteVersion, char)> {
        use crate::list::operation::ListOpKind;

        let info = &self.oplog.texts[&self.crdt_id];
        let cg = &self.oplog.cg;
        let mut chars = Vec::new();
        for (versions, op) in info.iter_xf_operations(cg) {
            let Some(op) = op else { continue };
            let range = op.loc.span.start..op.loc.span.end;
            match op.kind {
                ListOpKind::Ins => {
                    let text = op.content.as_deref().expect("insertions carry their text");
                    let inserted = (versions.start..versions.end)
                        .zip(text.chars())
                        .map(|(lv, ch)| (cg.agent_assignment.local_to_remote_version(lv), ch));
                    let start = range.start;
                    chars.splice(start..start, inserted);
                    if !op.loc.fwd {
                        chars[range].reverse();
                    }
                }
                ListOpKind::Del => {
                    chars.drain(range);
                }
            }
        }
        chars
    }

    /// Get a slice of the text as a String.
    ///
    /// Range is in Unicode characters (not bytes). This is more efficient than
    /// `content()` for extracting portions of large documents.
    ///
    /// # Example
    ///
    /// ```
    /// use diamond_types_extended::{Document, Uuid};
    ///
    /// let mut doc = Document::new();
    /// let alice = doc.create_agent(Uuid::from_u128(0xA11CE));
    ///
    /// doc.transact(alice, |tx| {
    ///     let id = tx.root().create_text("content");
    ///     tx.text_by_id(id).unwrap().insert(0, "Hello, world!");
    /// });
    ///
    /// let text = doc.root().get_text("content").unwrap();
    /// assert_eq!(text.slice(0..5), "Hello");
    /// assert_eq!(text.slice(7..12), "world");
    /// ```
    pub fn slice(&self, range: std::ops::Range<usize>) -> String {
        let rope = self.oplog.checkout_text(self.crdt_id);
        let borrowed = rope.borrow();
        borrowed.slice_chars(range).collect()
    }

    /// Iterate over characters in the text.
    ///
    /// More memory-efficient than `content()` for large documents when you
    /// only need to iterate.
    pub fn chars(&self) -> impl Iterator<Item = char> {
        // Note: We collect into a Vec because the JumpRope iterator borrows
        // the rope, and we can't return a borrowed iterator from a temporary.
        // For truly streaming access on huge documents, use slice() with ranges.
        let rope = self.oplog.checkout_text(self.crdt_id);
        let borrowed = rope.borrow();
        borrowed.chars().collect::<Vec<_>>().into_iter()
    }

    /// Get the length in Unicode characters.
    pub fn len(&self) -> usize {
        self.oplog.checkout_text(self.crdt_id).len_chars()
    }

    /// Check if the text is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Read-only reference to a Set CRDT.
///
/// Sets use OR-Set (Observed-Remove) semantics with add-wins conflict resolution.
pub struct SetRef<'a> {
    oplog: &'a OpLog,
    crdt_id: LV,
}

impl<'a> SetRef<'a> {
    pub(crate) fn new(oplog: &'a OpLog, crdt_id: LV) -> Self {
        Self { oplog, crdt_id }
    }

    /// Get the CRDT ID for this set.
    pub fn id(&self) -> CrdtId {
        CrdtId(self.crdt_id)
    }

    /// Check if the set contains a value.
    pub fn contains(&self, value: &Value) -> bool {
        let primitive: Primitive = value.clone().into();
        let set_data = self.oplog.checkout_set(self.crdt_id);
        set_data.contains(&primitive)
    }

    /// Check if the set contains a primitive string.
    pub fn contains_str(&self, s: &str) -> bool {
        let primitive = Primitive::Str(s.into());
        let set_data = self.oplog.checkout_set(self.crdt_id);
        set_data.contains(&primitive)
    }

    /// Check if the set contains a primitive integer.
    pub fn contains_int(&self, n: i64) -> bool {
        let primitive = Primitive::I64(n);
        let set_data = self.oplog.checkout_set(self.crdt_id);
        set_data.contains(&primitive)
    }

    /// Get the number of elements.
    pub fn len(&self) -> usize {
        self.oplog.checkout_set(self.crdt_id).len()
    }

    /// Check if the set is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Iterate over all values in the set.
    pub fn iter(&self) -> impl Iterator<Item = Value> + '_ {
        self.oplog.checkout_set(self.crdt_id)
            .into_iter()
            .map(|p| p.into())
    }

    /// Get all values as a Vec.
    pub fn to_vec(&self) -> Vec<Value> {
        self.iter().collect()
    }
}

/// Read-only reference to a Register CRDT.
///
/// Registers are single-value containers with LWW semantics.
pub struct RegisterRef<'a> {
    oplog: &'a OpLog,
    crdt_id: LV,
}

impl<'a> RegisterRef<'a> {
    pub(crate) fn new(oplog: &'a OpLog, crdt_id: LV) -> Self {
        Self { oplog, crdt_id }
    }

    /// Get the CRDT ID for this register.
    pub fn id(&self) -> CrdtId {
        CrdtId(self.crdt_id)
    }

    /// Get the current value.
    ///
    /// Returns the "winning" value according to LWW semantics.
    pub fn get(&self) -> Option<Value> {
        let state = self.oplog.checkout_register(self.crdt_id);
        Some(state.value.into())
    }

    /// Get the current value with conflict information.
    pub fn get_conflicted(&self) -> Option<Conflicted<Value>> {
        let state = self.oplog.checkout_register(self.crdt_id);
        Some(Conflicted {
            value: state.value.into(),
            conflicts: state.conflicts_with.into_iter().map(|rv| rv.into()).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;
    use crate::Document;

    #[test]
    fn prefix_lookup_visits_only_matches_and_the_first_key_beyond_them() {
        let mut doc = Document::new();
        let agent = doc.create_agent(Uuid::from_u128(1));
        for n in 0..256 {
            doc.writer(agent).root_set(&format!("a/{n}"), 1_i64);
            doc.writer(agent).root_set(&format!("z/{n}"), 1_i64);
        }
        doc.writer(agent).root_set("box/c/1", 1_i64);
        doc.writer(agent).root_set("box/c/2", 2_i64);
        let root = doc.root();
        super::PREFIX_VISITS.set(0);
        assert_eq!(root.keys_with_prefix("box/c/").count(), 2);
        assert_eq!(super::PREFIX_VISITS.get(), 3);
        super::PREFIX_VISITS.set(0);
        assert_eq!(root.keys_with_prefix("missing/").count(), 0);
        assert_eq!(super::PREFIX_VISITS.get(), 1);
    }

    #[test]
    fn test_map_ref_basic() {
        let mut doc = Document::new();
        let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

        doc.transact(alice, |tx| {
            tx.root().set("key", "value");
            tx.root().set("num", 42);
        });

        let root = doc.root();
        assert!(root.contains_key("key"));
        assert!(!root.contains_key("missing"));

        let val = root.get("key").unwrap();
        assert_eq!(val.as_str(), Some("value"));

        let num = root.get("num").unwrap();
        assert_eq!(num.as_int(), Some(42));
    }

    #[test]
    fn test_map_ref_nested() {
        let mut doc = Document::new();
        let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

        doc.transact(alice, |tx| {
            tx.root().create_map("nested");
        });

        doc.transact(alice, |tx| {
            if let Some(mut nested) = tx.get_map_mut(&["nested"]) {
                nested.set("inner", "value");
            }
        });

        let nested = doc.root().get_map("nested").unwrap();
        let inner = nested.get("inner").unwrap();
        assert_eq!(inner.as_str(), Some("value"));
    }

    #[test]
    fn test_text_ref_slice() {
        let mut doc = Document::new();
        let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

        doc.transact(alice, |tx| {
            let id = tx.root().create_text("content");
            tx.text_by_id(id).unwrap().insert(0, "Hello, world!");
        });

        let text = doc.root().get_text("content").unwrap();

        // Full content
        assert_eq!(text.content(), "Hello, world!");

        // Slices
        assert_eq!(text.slice(0..5), "Hello");
        assert_eq!(text.slice(7..12), "world");
        assert_eq!(text.slice(0..0), "");
        assert_eq!(text.slice(5..7), ", ");
    }

    #[test]
    fn test_text_ref_slice_unicode() {
        let mut doc = Document::new();
        let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

        doc.transact(alice, |tx| {
            let id = tx.root().create_text("emoji");
            // Each emoji is 1 unicode character but multiple bytes
            tx.text_by_id(id).unwrap().insert(0, "🎉🎊🎈");
        });

        let text = doc.root().get_text("emoji").unwrap();

        // Length is in unicode characters, not bytes
        assert_eq!(text.len(), 3);

        // Slice by character position
        assert_eq!(text.slice(0..1), "🎉");
        assert_eq!(text.slice(1..2), "🎊");
        assert_eq!(text.slice(2..3), "🎈");
    }

    #[test]
    fn test_text_ref_chars() {
        let mut doc = Document::new();
        let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

        doc.transact(alice, |tx| {
            let id = tx.root().create_text("content");
            tx.text_by_id(id).unwrap().insert(0, "abc");
        });

        let text = doc.root().get_text("content").unwrap();
        let chars: Vec<char> = text.chars().collect();

        assert_eq!(chars, vec!['a', 'b', 'c']);
    }

    #[test]
    fn test_map_ref_keys_owned() {
        let mut doc = Document::new();
        let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

        doc.transact(alice, |tx| {
            tx.root().set("b", 2i64);
            tx.root().set("a", 1i64);
            tx.root().create_map("c");
        });

        let keys = doc.root().keys_owned();
        assert_eq!(keys, vec!["a".to_string(), "b".to_string(), "c".to_string()]);
    }

    #[test]
    fn test_map_ref_entries_owned() {
        let mut doc = Document::new();
        let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

        doc.transact(alice, |tx| {
            tx.root().set("name", "Alice");
            tx.root().set("age", 30i64);
        });

        let entries = doc.root().entries_owned();
        assert_eq!(entries.len(), 2);

        // BTreeMap iteration is sorted by key
        assert_eq!(entries[0].0, "age");
        assert_eq!(entries[0].1.as_int(), Some(30));
        assert_eq!(entries[1].0, "name");
        assert_eq!(entries[1].1.as_str(), Some("Alice"));
    }
}
