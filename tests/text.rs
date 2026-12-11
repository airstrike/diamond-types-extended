//! Integration tests for Text CRDT

use diamond_types_extended::{Document, Uuid};

#[test]
fn test_text_creation() {
    let mut doc = Document::new();
    let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

    let text_id = doc.transact(alice, |tx| {
        tx.root().create_text("content")
    });

    // Text exists but is empty
    let text = doc.root().get_text("content").unwrap();
    assert!(text.is_empty());
    assert_eq!(text.len(), 0);
    assert_eq!(text.id(), text_id);
}

#[test]
fn test_text_insert() {
    let mut doc = Document::new();
    let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

    let text_id = doc.transact(alice, |tx| {
        tx.root().create_text("doc")
    });

    doc.transact(alice, |tx| {
        let mut text = tx.text_by_id(text_id).unwrap();
        text.insert(0, "Hello");
    });

    assert_eq!(doc.root().get_text("doc").unwrap().content(), "Hello");

    doc.transact(alice, |tx| {
        let mut text = tx.text_by_id(text_id).unwrap();
        text.insert(5, ", world!");
    });

    assert_eq!(doc.root().get_text("doc").unwrap().content(), "Hello, world!");
}

#[test]
fn test_text_delete() {
    let mut doc = Document::new();
    let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

    let text_id = doc.transact(alice, |tx| {
        tx.root().create_text("doc")
    });

    doc.transact(alice, |tx| {
        let mut text = tx.text_by_id(text_id).unwrap();
        text.insert(0, "Hello, world!");
    });

    doc.transact(alice, |tx| {
        let mut text = tx.text_by_id(text_id).unwrap();
        text.delete(5..13); // Delete ", world!"
    });

    assert_eq!(doc.root().get_text("doc").unwrap().content(), "Hello");
}

#[test]
fn test_text_replace() {
    let mut doc = Document::new();
    let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

    let text_id = doc.transact(alice, |tx| {
        tx.root().create_text("doc")
    });

    doc.transact(alice, |tx| {
        let mut text = tx.text_by_id(text_id).unwrap();
        text.insert(0, "Hello, world!");
    });

    doc.transact(alice, |tx| {
        let mut text = tx.text_by_id(text_id).unwrap();
        text.replace(7..12, "Rust"); // Replace "world" with "Rust"
    });

    assert_eq!(doc.root().get_text("doc").unwrap().content(), "Hello, Rust!");
}

#[test]
fn test_text_push() {
    let mut doc = Document::new();
    let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

    let text_id = doc.transact(alice, |tx| {
        tx.root().create_text("doc")
    });

    doc.transact(alice, |tx| {
        let mut text = tx.text_by_id(text_id).unwrap();
        text.push("Hello");
        text.push(", ");
        text.push("world!");
    });

    assert_eq!(doc.root().get_text("doc").unwrap().content(), "Hello, world!");
}

#[test]
fn test_text_clear() {
    let mut doc = Document::new();
    let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

    let text_id = doc.transact(alice, |tx| {
        tx.root().create_text("doc")
    });

    doc.transact(alice, |tx| {
        let mut text = tx.text_by_id(text_id).unwrap();
        text.insert(0, "Hello, world!");
    });

    assert!(!doc.root().get_text("doc").unwrap().is_empty());

    doc.transact(alice, |tx| {
        let mut text = tx.text_by_id(text_id).unwrap();
        text.clear();
    });

    assert!(doc.root().get_text("doc").unwrap().is_empty());
}

#[test]
fn test_text_unicode() {
    let mut doc = Document::new();
    let alice = doc.create_agent(Uuid::from_u128(0xA11CE));

    let text_id = doc.transact(alice, |tx| {
        tx.root().create_text("doc")
    });

    doc.transact(alice, |tx| {
        let mut text = tx.text_by_id(text_id).unwrap();
        text.insert(0, "Hello, 世界!");
    });

    let text = doc.root().get_text("doc").unwrap();
    assert_eq!(text.content(), "Hello, 世界!");
    // Length is in Unicode characters
    assert_eq!(text.len(), 10);
}

#[test]
fn identified_scalars_follow_native_sequence_order_and_keep_their_insertion_id() {
    let mut seed = Document::new();
    let init = Uuid::from_u128(1);
    let seed_agent = seed.create_agent(init);
    seed.transact(seed_agent, |tx| {
        let id = tx.root().create_text("doc");
        tx.text_by_id(id).unwrap().insert(0, "cé🙂x");
    });
    let chars = |doc: &Document| doc.get_text(&["doc"]).unwrap().identified_chars();
    let original = chars(&seed);
    assert_eq!(
        original.iter().map(|(_, c)| *c).collect::<String>(),
        "cé🙂x"
    );
    assert!(original.iter().all(|(id, _)| id.0 == init));
    assert!(original.windows(2).all(|v| v[0].0.1 + 1 == v[1].0.1));
    let copy = |doc: &Document| {
        let mut copy = Document::new();
        copy.merge_ops(doc.ops_since_remote(&Default::default()).into_owned())
            .unwrap();
        copy
    };
    let mut a = copy(&seed);
    let mut b = copy(&seed);
    let a_id = Uuid::from_u128(2);
    let b_id = Uuid::from_u128(3);
    let alice = a.create_agent(a_id);
    let bob = b.create_agent(b_id);
    a.transact(alice, |tx| {
        tx.get_text_mut(&["doc"]).unwrap().replace(1..3, "🌱")
    });
    b.transact(bob, |tx| {
        tx.get_text_mut(&["doc"]).unwrap().insert(2, "🙂B")
    });
    let added_a = chars(&a)
        .into_iter()
        .filter(|(id, _)| id.0 == a_id)
        .collect::<Vec<_>>();
    let added_b = chars(&b)
        .into_iter()
        .filter(|(id, _)| id.0 == b_id)
        .collect::<Vec<_>>();
    let aw = a.ops_since_remote(&seed.remote_version()).into_owned();
    let bw = b.ops_since_remote(&seed.remote_version()).into_owned();
    a.merge_ops(bw.clone()).unwrap();
    a.merge_ops(bw).unwrap();
    b.merge_ops(aw).unwrap();
    assert_eq!(chars(&a), chars(&b));
    assert_eq!(chars(&a), chars(&copy(&b)));
    let result = chars(&a);
    assert_eq!(
        result.iter().map(|(_, c)| *c).collect::<String>(),
        a.get_text(&["doc"]).unwrap().content()
    );
    assert_eq!(
        result
            .iter()
            .filter(|(id, _)| id.0 == init)
            .copied()
            .collect::<Vec<_>>(),
        [original[0], original[3]]
    );
    assert_eq!(
        result
            .iter()
            .filter(|(id, _)| id.0 == a_id)
            .copied()
            .collect::<Vec<_>>(),
        added_a
    );
    assert_eq!(
        result
            .iter()
            .filter(|(id, _)| id.0 == b_id)
            .copied()
            .collect::<Vec<_>>(),
        added_b
    );
}
