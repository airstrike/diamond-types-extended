use diamond_types_extended::{Document, ParseError, RemoteVersion, Uuid};

fn sync(source: &Document, target: &mut Document) {
    let ops = source
        .ops_since_remote(&target.remote_version())
        .into_owned();
    target.merge_ops(ops).unwrap();
}

fn writes(doc: &Document, since: &[RemoteVersion]) -> Vec<(RemoteVersion, i64)> {
    let map = doc.get_map(&["cells"]).unwrap();
    map.contributions_since("a1", since)
        .unwrap()
        .into_iter()
        .map(|write| (write.version, write.value.as_int().unwrap()))
        .collect()
}

fn set(doc: &mut Document, author: Uuid, value: i64) -> (RemoteVersion, i64) {
    let agent = doc.create_agent(author);
    assert!(doc.writer(agent).set(&["cells"], "a1", value));
    (doc.remote_version()[0], value)
}

#[test]
fn a_coalesced_batch_retains_same_value_superseded_and_concurrent_writes() {
    let mut seed = Document::new();
    let root = Uuid::from_u128(1);
    let creator = seed.create_agent(root);
    seed.writer(creator).root_create_map("cells");
    let first = set(&mut seed, root, 0);
    let mut a = Document::new();
    let mut b = Document::new();
    sync(&seed, &mut a);
    sync(&seed, &mut b);
    let alice = Uuid::from_u128(2);
    let bob = Uuid::from_u128(3);
    let one = set(&mut a, alice, 1);
    let repeated = set(&mut a, alice, 1);
    let two = set(&mut b, bob, 2);
    let unrelated = b.create_agent(bob);
    b.writer(unrelated).set(&["cells"], "b2", 100);
    b.writer(unrelated).set(&[], "a1", 101);

    for (left, right) in [(&a, &b), (&b, &a)] {
        let mut merged = Document::new();
        sync(left, &mut merged);
        sync(right, &mut merged);
        let last = set(&mut merged, root, 9);
        let mut receiver = Document::new();
        sync(&seed, &mut receiver);
        let prior = receiver.remote_version();
        sync(&merged, &mut receiver);

        for doc in [&merged, &receiver] {
            // The replica can order the concurrent branch either way; Alice's
            // two consecutive writes and the last write retain causal order.
            let delta = writes(doc, &prior);
            assert!(
                delta == [one, repeated, two, last]
                    || delta == [two, one, repeated, last]
                    || delta == [one, two, repeated, last]
            );
            assert_eq!(
                writes(doc, &[one.0, two.0, two.0, first.0]),
                [repeated, last]
            );
            assert_eq!(writes(doc, &[one.0, repeated.0]), [two, last]);
            assert_eq!(writes(doc, &[two.0]), [one, repeated, last]);
            assert_eq!(writes(doc, &[])[0], first);
            assert!(writes(doc, &doc.remote_version()).is_empty());
        }
        let before_retry = receiver.remote_version();
        receiver
            .merge_ops(merged.ops_since_remote(&prior).into_owned())
            .unwrap();
        assert!(writes(&receiver, &before_retry).is_empty());
    }
}

#[test]
fn changed_map_identity_does_not_replay_a_previous_maps_registers() {
    let mut source = Document::new();
    let agent = source.create_agent(Uuid::from_u128(1));
    source.writer(agent).root_create_map("cells");
    source.writer(agent).set(&["cells"], "a1", 1);
    let old = source.remote_version();
    source.writer(agent).root_create_map("cells");
    let new = set(&mut source, Uuid::from_u128(1), 2);
    assert_eq!(writes(&source, &[]), [new]);
    assert_eq!(writes(&source, &old), [new]);
}

#[test]
fn unknown_heads_are_refused_even_when_the_key_does_not_exist() {
    let mut doc = Document::new();
    let writer = Uuid::from_u128(7);
    let agent = doc.create_agent(writer);
    doc.writer(agent).set(&[], "key", "value");
    let known = doc.remote_version()[0];
    for unknown in [
        RemoteVersion(writer, u64::MAX),
        RemoteVersion(Uuid::from_u128(8), 0),
    ] {
        for key in ["key", "absent"] {
            assert!(matches!(
                doc.root().contributions_since(key, &[known, unknown]),
                Err(ParseError::InvalidRemoteID(_))
            ));
        }
    }
    assert!(
        doc.root()
            .contributions_since("absent", &[known])
            .unwrap()
            .is_empty()
    );
}
