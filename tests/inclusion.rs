use diamond_types_extended::{Document, Frontier, ParseError, SerializedOpsOwned, Uuid};

fn export(doc: &Document) -> SerializedOpsOwned {
    let bytes = postcard::to_allocvec(&doc.ops_since(&Frontier::root())).unwrap();
    postcard::from_bytes(&bytes).unwrap()
}

fn write(doc: &mut Document, author: u128, key: &str, value: i64) {
    let agent = doc.create_agent(Uuid::from_u128(author));
    doc.writer(agent).root_set(key, value);
}

#[test]
fn a_later_winner_cannot_hide_a_different_write() {
    let mut original = Document::new();
    write(&mut original, 1, "price", 50);
    let base = export(&original);
    write(&mut original, 1, "price", 80);
    let required = export(&original);
    write(&mut original, 2, "price", 95);
    let stored = export(&original);

    let mut other = Document::new();
    other.merge_ops(base.clone()).unwrap();
    write(&mut other, 1, "price", 81);
    write(&mut other, 2, "price", 95);
    let inconsistent = export(&other);
    assert_eq!(original.checkout(), other.checkout());
    assert_eq!(original.remote_version(), other.remote_version());

    // Replaying a known identity cannot detect this difference.
    let before = other.version().clone();
    other.merge_ops(required.clone()).unwrap();
    assert_eq!(other.version(), &before);
    assert_eq!(other.root().get("price").unwrap().as_int(), Some(95));

    assert_eq!(base.includes(&required), Ok(false));
    assert_eq!(stored.includes(&required), Ok(true));
    assert_eq!(required.includes(&stored), Ok(false));
    assert_eq!(stored.includes(&stored), Ok(true));
    for checkpoint in [&required, &stored] {
        assert_eq!(
            inconsistent.includes(checkpoint),
            Err(ParseError::ConflictingOperation)
        );
    }
}

#[test]
fn parent_order_is_portable_but_parent_identity_is_exact() {
    let mut a = Document::new();
    let mut b = Document::new();
    write(&mut a, 1, "first", 1);
    write(&mut b, 2, "second", 2);

    let joined = |first: &Document, second: &Document| {
        let mut doc = Document::new();
        doc.merge_ops(export(first)).unwrap();
        doc.merge_ops(export(second)).unwrap();
        write(&mut doc, 3, "sum", 3);
        doc
    };
    let forward = joined(&a, &b);
    let reverse = joined(&b, &a);
    let expected = export(&forward);
    assert_eq!(export(&reverse).includes(&expected), Ok(true));

    write(&mut b, 3, "sum", 3);
    // The absent first branch cannot conceal a conflict in the third writer.
    assert_eq!(
        export(&b).includes(&expected),
        Err(ParseError::ConflictingOperation)
    );
    b.merge_ops(export(&a)).unwrap();
    assert_eq!(forward.checkout(), b.checkout());
    assert_eq!(
        export(&b).includes(&expected),
        Err(ParseError::ConflictingOperation)
    );
}

#[test]
fn an_insert_may_extend_a_matching_unicode_prefix() {
    let sample = |content: &str| {
        let mut doc = Document::new();
        let a = doc.create_agent(Uuid::from_u128(1));
        doc.writer(a).root_create_text("title");
        assert!(doc.writer(a).text_push(&["title"], content));
        export(&doc)
    };
    let prefix = sample("a🎵é");
    let longer = sample("a🎵é!");
    assert_eq!(longer.includes(&prefix), Ok(true));
    assert_eq!(prefix.includes(&longer), Ok(false));
    assert_eq!(
        sample("a🎶é!").includes(&prefix),
        Err(ParseError::ConflictingOperation)
    );
}
