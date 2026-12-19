use crate::rle::{MergableSpan, SplitableSpanCtx};
use crate::set::SerializedSetOp;
use crate::{
    CausalGraph, CreateValue, Document, Frontier, ParseError, Primitive, RemoteVersion,
    SerializedOpsOwned, Uuid,
};

fn export(doc: &Document) -> SerializedOpsOwned {
    let bytes = postcard::to_allocvec(&doc.ops_since(&Frontier::root())).unwrap();
    postcard::from_bytes(&bytes).unwrap()
}

fn rejected(good: &SerializedOpsOwned, bad: &SerializedOpsOwned) {
    assert!(bad.includes(good).is_err());
    assert!(good.includes(bad).is_err());
}

fn split(ops: &mut SerializedOpsOwned, index: usize) {
    let (target, id, op) = &mut ops.text_ops[index];
    let rest = op.truncate_ctx(1, &ops.text_context);
    let tail = (*target, RemoteVersion(id.0, id.1 + 1), rest);
    ops.text_ops.insert(index + 1, tail);
}

#[test]
fn incomplete_and_invalid_histories_are_not_stale_cuts() {
    let mut doc = Document::new();
    let a = doc.create_agent(Uuid::from_u128(1));
    let empty = export(&doc);
    doc.writer(a).root_create_text("text");
    let base = doc.remote_version();
    doc.writer(a).text_push(&["text"], "α");
    let full = export(&doc);
    assert_eq!(full.includes(&empty), Ok(true));
    assert_eq!(empty.includes(&full), Ok(false));
    rejected(&full, &doc.ops_since_remote(&base).into_owned());
    let mut bad = full.clone();
    bad.text_context.ins_content[0] = 0xff;
    rejected(&full, &bad);
    bad = full.clone();
    bad.cg_changes.pop();
    rejected(&full, &bad);
}

#[test]
fn repeated_graph_entries_must_agree_even_inside_a_known_prefix() {
    let mut doc = Document::new();
    let author = Uuid::from_u128(1);
    let a = doc.create_agent(author);
    doc.writer(a).root_set("key", 1);
    doc.writer(a).root_set("key", 2);
    let prefix = export(&doc);
    doc.writer(a).root_set("key", 3);
    let full = export(&doc);

    let mut replay = full.clone();
    replay.cg_changes = [prefix.cg_changes, full.cg_changes.clone()].concat();
    assert_eq!(replay.includes(&full), Ok(true));
    assert_eq!(full.includes(&replay), Ok(true));

    let mut divergent = CausalGraph::new();
    let agent = divergent.get_or_create_agent_id(author);
    divergent.assign_local_op_with_parents(&[], agent, 1);
    divergent.assign_local_op_with_parents(&[], agent, 1);
    let fork = divergent.serialize_changes_since(&[]);
    replay.cg_changes = [fork.clone(), full.cg_changes.clone()].concat();
    rejected(&full, &replay);
    replay.cg_changes = [full.cg_changes.clone(), fork].concat();
    rejected(&full, &replay);
}

#[test]
fn hidden_map_writes_include_their_container_key_and_value() {
    let mut doc = Document::new();
    let a = doc.create_agent(Uuid::from_u128(1));
    doc.writer(a).root_create_map("one");
    let one = doc.remote_version()[0];
    doc.writer(a).root_create_map("two");
    let two = doc.remote_version()[0];
    doc.writer(a).set(&["one"], "key", 80);
    doc.writer(a).root_set("one", false);
    let full = export(&doc);
    let index = full.map_ops.iter().position(|op| op.0 == one).unwrap();
    let mut copy = full.clone();
    copy.map_ops[index].0 = two;
    rejected(&full, &copy);
    copy = full.clone();
    copy.map_ops[index].2 = "other".into();
    rejected(&full, &copy);
    copy = full.clone();
    copy.map_ops.push(copy.map_ops[index].clone());
    copy.map_ops.reverse();
    assert_eq!(full.includes(&copy), Ok(true));
    copy.map_ops[0].3 = CreateValue::Primitive(Primitive::I64(81));
    rejected(&full, &copy);
    copy = full.clone();
    copy.map_ops.remove(index);
    rejected(&full, &copy);
}

#[test]
fn signed_zeros_remain_distinct_in_single_and_repeated_writes() {
    let mut doc = Document::new();
    let a = doc.create_agent(Uuid::from_u128(1));
    doc.writer(a).root_set("zero", 0.0);
    let positive = export(&doc);
    let mut other = Document::new();
    let b = other.create_agent(Uuid::from_u128(1));
    other.writer(b).root_set("zero", -0.0);
    let mut negative = export(&other);
    assert_ne!(
        postcard::to_allocvec(&positive).unwrap(),
        postcard::to_allocvec(&negative).unwrap()
    );
    rejected(&positive, &negative);
    negative.map_ops.push(positive.map_ops[0].clone());
    rejected(&positive, &negative);
}

#[test]
fn a_second_backspace_reverses_the_exported_delete_run() {
    let mut doc = Document::new();
    let a = doc.create_agent(Uuid::from_u128(1));
    doc.writer(a).root_create_text("text");
    doc.writer(a).text_push(&["text"], "abc");
    doc.writer(a).text_delete(&["text"], 2..3);
    let first = export(&doc);
    doc.writer(a).text_delete(&["text"], 1..2);
    let second = export(&doc);
    assert!(first.text_ops[1].2.loc.fwd);
    assert!(!second.text_ops[1].2.loc.fwd);
    assert_eq!(doc.text_content(&["text"]).as_deref(), Some("a"));
    assert_eq!(second.includes(&first), Ok(true));
    assert_eq!(first.includes(&second), Ok(false));
}

#[test]
fn the_same_middle_delete_can_belong_to_either_run() {
    let mut doc = Document::new();
    let a = doc.create_agent(Uuid::from_u128(1));
    doc.writer(a).root_create_text("text");
    doc.writer(a).text_push(&["text"], "abcd");
    for position in [2, 2, 1] {
        doc.writer(a).text_delete(&["text"], position..position + 1);
    }
    let left = export(&doc);
    let mut right = left.clone();
    // Regroup [2, 2], [1] as [2], [2, 1]. Only intersection isolates the
    // middle delete, which carries opposite directions in the two runs.
    split(&mut right, 1);
    let (_, _, last) = right.text_ops.pop().unwrap();
    right.text_ops[2].2.append(last);
    assert!(left.text_ops[1].2.loc.fwd);
    assert!(!right.text_ops[2].2.loc.fwd);
    assert_eq!(left.includes(&right), Ok(true));
    assert_eq!(right.includes(&left), Ok(true));
}

#[test]
fn deleting_b_then_c_differs_from_deleting_c_then_b_even_when_split() {
    let deletes = |first: usize| {
        let mut doc = Document::new();
        let a = doc.create_agent(Uuid::from_u128(1));
        doc.writer(a).root_create_text("text");
        doc.writer(a).text_push(&["text"], "abc");
        doc.writer(a).text_delete(&["text"], first..first + 1);
        doc.writer(a).text_delete(&["text"], 1..2);
        assert_eq!(doc.text_content(&["text"]).as_deref(), Some("a"));
        let run = export(&doc);
        let mut parts = run.clone();
        split(&mut parts, 1);
        assert_eq!(run.includes(&parts), Ok(true));
        assert_eq!(parts.includes(&run), Ok(true));
        [run, parts]
    };
    let forward = deletes(1);
    let reverse = deletes(2);
    for a in &forward {
        for b in &reverse {
            assert_eq!(a.includes(b), Err(ParseError::ConflictingOperation));
            assert_eq!(b.includes(a), Err(ParseError::ConflictingOperation));
        }
    }
}

#[test]
fn text_splits_keep_positions_direction_and_every_scalar() {
    let mut doc = Document::new();
    let a = doc.create_agent(Uuid::from_u128(1));
    doc.writer(a).root_create_text("text");
    doc.writer(a).text_push(&["text"], "𝄞aβé");
    doc.writer(a).text_delete(&["text"], 1..4);
    let full = export(&doc);
    let mut parts = full.clone();
    for index in [1, 0] {
        split(&mut parts, index);
    }
    assert_eq!(parts.includes(&full), Ok(true));
    assert_eq!(full.includes(&parts), Ok(true));

    let mut bad = parts.clone();
    bad.text_ops[0].2.loc.fwd = false;
    rejected(&full, &bad);
    bad = parts.clone();
    bad.text_ops[3].2.transpose_to(0);
    rejected(&full, &bad);
    bad = parts.clone();
    bad.text_context.ins_content = "𝄞aβè".as_bytes().to_vec();
    rejected(&full, &bad);
    bad = parts.clone();
    bad.text_ops[1].1.1 -= 1;
    rejected(&full, &bad);
    bad = parts.clone();
    bad.text_ops.push(bad.text_ops[1].clone());
    rejected(&full, &bad);
    bad = parts.clone();
    bad.text_ops[0].2.content_pos = None;
    rejected(&full, &bad);
    bad = parts;
    bad.text_ops[0].1.1 = u64::MAX;
    rejected(&full, &bad);
}

#[test]
fn set_removals_name_the_same_adds_in_any_order() {
    let mut doc = Document::new();
    let a = doc.create_agent(Uuid::from_u128(1));
    doc.writer(a).root_create_set("tags");
    doc.writer(a).set_add(&["tags"], "yes");
    doc.writer(a).set_add(&["tags"], "yes");
    doc.writer(a).set_remove(&["tags"], "yes");
    let full = export(&doc);
    let mut copy = full.clone();
    let SerializedSetOp::Remove { tags, .. } = &mut copy.set_ops[2].2 else {
        panic!("the last operation removed both additions");
    };
    assert_eq!(tags.len(), 2);
    tags.reverse();
    assert_eq!(copy.includes(&full), Ok(true));
    if let SerializedSetOp::Remove { tags, .. } = &mut copy.set_ops[2].2 {
        tags.pop();
    }
    rejected(&full, &copy);
    copy = full.clone();
    copy.set_ops[2].2 = copy.set_ops[0].2.clone();
    rejected(&full, &copy);
    copy = full.clone();
    copy.set_ops.push(copy.set_ops[0].clone());
    rejected(&full, &copy);
}
