use diamond_types_extended::{
    Document, ParseError, RemoteVersion, SerializedOps, SerializedOpsOwned, Uuid,
};

fn wire(ops: SerializedOps<'_>) -> SerializedOpsOwned {
    postcard::from_bytes(&postcard::to_allocvec(&ops).unwrap()).unwrap()
}

fn sync(source: &Document, target: &mut Document) {
    let ops = source.ops_since_remote(&target.remote_version());
    target.merge_ops(wire(ops)).unwrap();
}

fn apply(source: &Document, target: &mut Document, end: &[RemoteVersion]) {
    let ops = source
        .ops_between_remote(&target.remote_version(), end)
        .unwrap();
    target.merge_ops(wire(ops)).unwrap();
}

#[test]
fn a_bounded_frame_restores_a_register_under_a_later_hidden_map() {
    let mut source = Document::new();
    let agent = source.create_agent(Uuid::from_u128(1));
    source.writer(agent).create_map(&[], "deck");
    source.writer(agent).set(&["deck"], "color", "red");
    let red = source.remote_version();
    source.writer(agent).set(&["deck"], "color", "blue");
    let blue = source.remote_version();
    source.writer(agent).set(&[], "deck", false);

    let mut reader = Document::new();
    apply(&source, &mut reader, &red);
    assert_eq!(reader.remote_version(), red);
    assert_eq!(
        reader
            .get_map(&["deck"])
            .unwrap()
            .get("color")
            .unwrap()
            .as_str(),
        Some("red")
    );
    apply(&source, &mut reader, &blue);
    assert_eq!(
        reader
            .get_map(&["deck"])
            .unwrap()
            .get("color")
            .unwrap()
            .as_str(),
        Some("blue")
    );
    assert!(source.ops_between_remote(&blue, &blue).unwrap().is_empty());
    apply(&source, &mut reader, &source.remote_version());
    assert_eq!(reader.checkout(), source.checkout());
}

#[test]
fn an_independent_seal_can_advance_while_a_causal_child_must_wait() {
    let mut author = Document::new();
    let a = author.create_agent(Uuid::from_u128(1));
    author.writer(a).set(&[], "color", "red");
    let red = author.remote_version()[0];
    author.writer(a).set(&[], "color", "blue");
    let open = author.remote_version()[0];

    let mut independent = Document::new();
    let b = independent.create_agent(Uuid::from_u128(2));
    independent.writer(b).set(&[], "other", true);
    let sealed = independent.remote_version()[0];

    let mut child = Document::new();
    sync(&author, &mut child);
    let c = child.create_agent(Uuid::from_u128(3));
    child.writer(c).set(&[], "dependent", true);
    let dependent = child.remote_version()[0];

    let mut staging = Document::new();
    sync(&author, &mut staging);
    sync(&independent, &mut staging);
    sync(&child, &mut staging);
    assert!(
        !staging
            .frontier_contains_version(&[red, sealed], open)
            .unwrap()
    );
    assert!(
        staging
            .frontier_contains_version(&[dependent], open)
            .unwrap()
    );
    assert!(!staging.frontier_contains_version(&[], open).unwrap());
    let mut reader = Document::new();
    apply(&staging, &mut reader, &[sealed]);
    assert!(matches!(
        staging.ops_between_remote(&[sealed], &[red]),
        Err(ParseError::BaseOutsideFrontier)
    ));
    apply(&staging, &mut reader, &[sealed, red, sealed]);
    assert_eq!(reader.root().get("color").unwrap().as_str(), Some("red"));
    assert!(reader.root().contains_key("other"));
    assert!(!reader.root().contains_key("dependent"));

    let end = [dependent, red, sealed, open, dependent];
    apply(&staging, &mut reader, &end);
    assert_eq!(reader.checkout(), staging.checkout());
    assert!(
        staging
            .ops_between_remote(&end, &reader.remote_version())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn unknown_versions_and_missing_prerequisites_fail_without_advancing() {
    let mut source = Document::new();
    let author = Uuid::from_u128(1);
    let a = source.create_agent(author);
    source.writer(a).set(&[], "base", 1i64);
    let base = source.remote_version();
    source.writer(a).set(&[], "second", 2i64);
    let end = source.remote_version();
    for missing in [
        RemoteVersion(Uuid::from_u128(2), 0),
        RemoteVersion(author, u64::MAX),
    ] {
        assert!(source.ops_between_remote(&[missing], &end).is_err());
        assert!(source.ops_between_remote(&base, &[missing]).is_err());
        assert!(source.frontier_contains_version(&end, missing).is_err());
        assert!(
            source
                .frontier_contains_version(&[missing], base[0])
                .is_err()
        );
    }
    assert!(matches!(
        source.ops_between_remote(&end, &base),
        Err(ParseError::BaseOutsideFrontier)
    ));
    let suffix = wire(source.ops_between_remote(&base, &end).unwrap());
    let mut reader = Document::new();
    assert!(reader.merge_ops(suffix.clone()).is_err());
    assert!(reader.remote_version().is_empty());
    apply(&source, &mut reader, &base);
    reader.merge_ops(suffix).unwrap();
    assert_eq!(reader.checkout(), source.checkout());
}

#[test]
fn text_runs_can_be_cut_between_unicode_characters_and_set_removals_keep_their_tags() {
    let mut source = Document::new();
    let author = Uuid::from_u128(1);
    let agent = source.create_agent(author);
    source.writer(agent).create_set(&[], "tags");
    source.writer(agent).set_add(&["tags"], "tag");
    source.writer(agent).create_text(&[], "title");
    let start = source.remote_version()[0];
    source.writer(agent).text_push(&["title"], "aβ🍎文");
    let middle = RemoteVersion(author, start.1 + 2);
    let full_text = source.remote_version();
    source.writer(agent).set_remove(&["tags"], "tag");
    let removed = source.remote_version();
    source.writer(agent).set_add(&["tags"], "again");
    let before_delete = source.remote_version()[0];
    source.writer(agent).text_delete(&["title"], 0..2);

    let mut reader = Document::new();
    apply(&source, &mut reader, &[middle]);
    assert_eq!(reader.text_content(&["title"]).as_deref(), Some("aβ"));
    assert!(reader.root().get_set("tags").unwrap().contains_str("tag"));
    apply(&source, &mut reader, &full_text);
    assert_eq!(reader.text_content(&["title"]).as_deref(), Some("aβ🍎文"));
    apply(&source, &mut reader, &removed);
    assert!(reader.root().get_set("tags").unwrap().is_empty());
    apply(
        &source,
        &mut reader,
        &[RemoteVersion(author, before_delete.1 + 1)],
    );
    assert_eq!(reader.text_content(&["title"]).as_deref(), Some("β🍎文"));
    apply(&source, &mut reader, &source.remote_version());
    assert_eq!(reader.text_content(&["title"]).as_deref(), Some("🍎文"));
    assert!(reader.root().get_set("tags").unwrap().contains_str("again"));
    assert_eq!(reader.checkout(), source.checkout());
}

#[test]
fn dependent_ranges_on_either_side_of_a_known_branch_export_in_causal_order() {
    let mut sender = Document::new();
    let a = sender.create_agent(Uuid::from_u128(10));
    sender.writer(a).set(&[], "root", true);
    let mut receiver = Document::new();
    sync(&sender, &mut receiver);

    sender.writer(a).set(&[], "first", 1i64);
    let b = receiver.create_agent(Uuid::from_u128(20));
    receiver.writer(b).set(&[], "branch", true);
    sync(&receiver, &mut sender);
    sender.writer(a).set(&[], "after both", 2i64);

    let known = receiver.remote_version();
    let tip = sender.remote_version();
    let expected = sender.checkout();
    let catch_up = wire(sender.ops_since_remote(&known));
    sender.writer(a).set(&[], "later", true);
    let bounded = wire(sender.ops_between_remote(&known, &tip).unwrap());
    let base = wire(receiver.ops_since_remote(&Default::default()));
    for frame in [catch_up, bounded] {
        let mut reader = Document::new();
        reader.merge_ops(base.clone()).unwrap();
        reader.merge_ops(frame.clone()).unwrap();
        assert_eq!(reader.checkout(), expected);
        assert_eq!(reader.remote_version(), tip);
        assert!(reader.merge_ops_with_changes(frame).unwrap().is_empty());
    }
}
