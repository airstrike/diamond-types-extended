use diamond_types_extended::{
    Contribution, Document, Frontier, MapChange, RemoteVersion, Uuid, Value,
};

fn change(path: &[&str], key: &str) -> MapChange {
    MapChange {
        path: path.iter().map(|key| key.to_string()).collect(),
        key: key.to_string(),
    }
}

fn sync(source: &Document, target: &mut Document) -> Vec<MapChange> {
    let ops = source.ops_since_remote(&target.remote_version()).into();
    target.merge_ops_with_changes(ops).unwrap()
}

#[test]
fn a_merge_returns_the_keys_it_changed() {
    let mut source = Document::new();
    let mut target = Document::new();
    let agent = source.create_agent(Uuid::from_u128(7));
    let mut writer = source.writer(agent);
    writer.create_map(&[], "deck");
    writer.create_map(&["deck"], "slide/one");
    writer.set(&["deck", "slide/one"], "color", "red");
    writer.set(&["deck", "slide/one"], "color", "blue");
    writer.create_text(&[], "title");
    assert_eq!(
        sync(&source, &mut target),
        [
            change(&[], "deck"),
            change(&[], "title"),
            change(&["deck"], "slide/one"),
            change(&["deck", "slide/one"], "color"),
        ]
    );
    let retry = source.ops_since(&Frontier::root()).into();
    assert!(target.merge_ops_with_changes(retry).unwrap().is_empty());

    source.transact(agent, |tx| {
        tx.get_text_mut(&["title"]).unwrap().insert(0, "edited")
    });
    assert!(sync(&source, &mut target).is_empty());
    source
        .writer(agent)
        .set(&["deck", "slide/one"], "color", "blue");
    assert_eq!(
        sync(&source, &mut target),
        [change(&["deck", "slide/one"], "color")]
    );
}

#[test]
fn concurrent_maps_at_one_path_report_only_writes_to_the_visible_map() {
    let mut winner = Document::new();
    let high = winner.create_agent(Uuid::from_u128(99));
    winner.writer(high).create_map(&[], "deck");
    winner.writer(high).set(&["deck"], "title", "visible");
    let mut loser = Document::new();
    let low = loser.create_agent(Uuid::from_u128(1));
    loser.writer(low).create_map(&[], "deck");
    loser.writer(low).set(&["deck"], "title", "hidden");

    let mut target = Document::new();
    sync(&winner, &mut target);
    assert_eq!(sync(&loser, &mut target), [change(&[], "deck")]);
    loser.writer(low).set(&["deck"], "title", "still hidden");
    assert!(sync(&loser, &mut target).is_empty());
    assert_eq!(
        target
            .get_map(&["deck"])
            .unwrap()
            .get("title")
            .unwrap()
            .as_str(),
        Some("visible")
    );

    let mut reverse = Document::new();
    sync(&loser, &mut reverse);
    assert_eq!(
        sync(&winner, &mut reverse),
        [change(&[], "deck"), change(&["deck"], "title")]
    );
    assert_eq!(target.checkout(), reverse.checkout());
}

#[test]
fn a_changed_parent_names_a_previously_hidden_subtree_that_becomes_visible() {
    let mut high = Document::new();
    let agent = high.create_agent(Uuid::from_u128(3));
    high.writer(agent).create_map(&[], "deck");
    let mut middle = Document::new();
    let agent = middle.create_agent(Uuid::from_u128(2));
    middle.writer(agent).create_map(&[], "deck");
    middle
        .writer(agent)
        .set(&["deck"], "title", "previously hidden");
    let mut target = Document::new();
    sync(&high, &mut target);
    sync(&middle, &mut target);
    assert!(target.get_map(&["deck"]).unwrap().get("title").is_none());

    // This write supersedes only the high-ranked map. The already-known
    // middle-ranked map now wins, without receiving any new child writes.
    let mut low = Document::new();
    sync(&high, &mut low);
    let agent = low.create_agent(Uuid::from_u128(1));
    low.writer(agent).set(&[], "deck", false);
    assert_eq!(sync(&low, &mut target), [change(&[], "deck")]);
    assert_eq!(
        target
            .get_map(&["deck"])
            .unwrap()
            .get("title")
            .unwrap()
            .as_str(),
        Some("previously hidden")
    );
}

#[test]
fn contributions_name_each_concurrent_writer() {
    let mut writers = Vec::new();
    for writer in 1..=3 {
        let mut doc = Document::new();
        let agent = doc.create_agent(Uuid::from_u128(writer));
        doc.writer(agent).set(&[], "first", true);
        doc.writer(agent).set(&[], "color", "same");
        writers.push(doc);
    }
    let contribution = |writer| Contribution {
        version: RemoteVersion(Uuid::from_u128(writer), 1),
        value: Value::Str("same".into()),
    };
    for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
        let mut peer = Document::new();
        assert!(peer.root().contributions("color").is_none());
        for i in order {
            assert!(sync(&writers[i], &mut peer).contains(&change(&[], "color")));
        }
        let current = peer.root().contributions("color").unwrap();
        assert_eq!(current.value, contribution(3));
        assert_eq!(current.conflicts, [contribution(2), contribution(1)]);
        assert_eq!(peer.root().get("color").unwrap(), current.value.value);
    }
}

#[test]
fn an_exact_write_survives_supersession_coalescing_and_snapshot_reload() {
    let mut source = Document::new();
    let a = Uuid::from_u128(1);
    let author = source.create_agent(a);
    source.writer(author).create_map(&[], "deck");
    source.writer(author).create_map(&[], "other");
    source.writer(author).set(&["deck"], "color", "red");
    let red = source.remote_version()[0];
    source.writer(author).set(&["other"], "color", "amber");
    source.writer(author).set(&["deck"], "stroke", true);
    source.writer(author).set(&["deck"], "color", "blue");

    let mut receiver = Document::new();
    let b = Uuid::from_u128(2);
    let colleague = receiver.create_agent(b);
    for _ in 0..=red.1 {
        receiver.writer(colleague).set(&[], "unrelated", false);
    }
    sync(&source, &mut receiver);
    let bytes = postcard::to_allocvec(&receiver.ops_since(&Frontier::root())).unwrap();
    let mut cold = Document::new();
    cold.merge_ops(postcard::from_bytes(&bytes).unwrap())
        .unwrap();
    for peer in [&receiver, &cold] {
        let deck = peer.root().get_map("deck").unwrap();
        let current = deck.contributions("color").unwrap();
        assert_eq!(current.value.value.as_str(), Some("blue"));
        assert!(current.conflicts.is_empty());
        let exact = deck.contribution_at("color", red).unwrap();
        assert_eq!(exact.version, red);
        assert_eq!(exact.value.as_str(), Some("red"));
        assert!(deck.contribution_at("stroke", red).is_none());
        assert!(
            peer.root()
                .get_map("other")
                .unwrap()
                .contribution_at("color", red)
                .is_none()
        );
        assert!(
            deck.contribution_at("color", RemoteVersion(b, red.1))
                .is_none()
        );
        assert!(
            deck.contribution_at("color", RemoteVersion(Uuid::from_u128(3), red.1))
                .is_none()
        );
        assert!(
            deck.contribution_at("color", RemoteVersion(a, u64::MAX))
                .is_none()
        );
    }
}

#[test]
fn a_replicated_exclusion_preserves_delayed_contributions_and_redo() {
    let mut seed = Document::new();
    let seed_agent = seed.create_agent(Uuid::from_u128(1));
    seed.writer(seed_agent).set(&[], "color", "white");

    let mut alice = Document::new();
    sync(&seed, &mut alice);
    let author = alice.create_agent(Uuid::from_u128(3));
    alice.writer(author).set(&[], "color", "blue");
    let blue = alice.root().contributions("color").unwrap().value.version;
    let undone = format!("undo/{}/{}", blue.0, blue.1);
    let mut bob = Document::new();
    sync(&seed, &mut bob);
    let colleague = bob.create_agent(Uuid::from_u128(2));
    bob.writer(colleague).set(&[], "color", "green");
    let green = bob.root().contributions("color").unwrap().value.version;
    let projected = |doc: &Document| {
        let excluded = if doc.root().get(&undone) == Some(Value::Bool(true)) {
            &[blue][..]
        } else {
            &[]
        };
        doc.root()
            .contributions_excluding("color", excluded)
            .unwrap()
            .value
    };
    // A separate register carries the original write's undo/redo state. No
    // compensating color write observes and supersedes a colleague's color.
    alice.writer(author).set(&[], &undone, true);
    assert_eq!(projected(&alice).value.as_str(), Some("white"));
    assert!(
        alice
            .root()
            .contributions_excluding("color", &[blue, RemoteVersion(Uuid::from_u128(1), 0)])
            .is_none()
    );

    for colleague_first in [false, true] {
        let mut peer = Document::new();
        if colleague_first {
            sync(&bob, &mut peer);
            sync(&alice, &mut peer);
        } else {
            sync(&alice, &mut peer);
            assert_eq!(projected(&peer).value.as_str(), Some("white"));
            sync(&bob, &mut peer);
        }
        assert_eq!(projected(&peer).version, green);
        let mut reopened = Document::new();
        sync(&peer, &mut reopened);
        assert_eq!(projected(&reopened).version, green);
        let author = reopened.create_agent(blue.0);
        reopened.writer(author).set(&[], &undone, false);
        sync(&reopened, &mut peer);
        assert_eq!(projected(&peer).version, blue);
    }
}
