use diamond_types_extended::{Document, Uuid};

#[test]
fn a_prefix_stays_inside_one_map_even_at_its_last_key() {
    let mut doc = Document::new();
    let writer = doc.create_agent(Uuid::from_u128(1));
    for name in ["deck", "other"] {
        doc.writer(writer).root_create_map(name);
    }
    for key in ["a", "a/c", "a/c/", "a/c/🟩", "a/d", "b/c/1"] {
        assert!(doc.writer(writer).set(&["deck"], key, 1_i64));
    }
    assert!(doc.writer(writer).set(&["other"], "b/c/2", 2_i64));
    let deck = doc.get_map(&["deck"]).unwrap();
    let matching = |prefix: &str| {
        deck.keys_with_prefix(prefix)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(matching("a/c/"), ["a/c/", "a/c/🟩"]);
    assert_eq!(matching("b/c/"), ["b/c/1"]);
    assert!(matching("a/c/missing").is_empty());
    assert!(matching("z").is_empty());
    assert_eq!(matching(""), deck.keys_owned());
    assert_eq!(
        doc.root().keys_with_prefix("de").collect::<Vec<_>>(),
        ["deck"]
    );
}
