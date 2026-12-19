use crate::rle::HasLength;

use crate::{AgentId, CausalGraph, DTRange, Frontier, KVPair, LV};
use crate::causalgraph::agent_assignment::AgentAssignment;
use crate::causalgraph::agent_span::AgentSpan;
// use bumpalo::collections::vec::Vec as BumpVec;
use crate::causalgraph::entry::CGEntry;
use crate::encoding::bufparser::BufParser;
use crate::encoding::map::{ReadAgentMap, ReadMap, WriteMap};
use crate::encoding::Merger;
use crate::encoding::parents::{read_parents_raw, write_parents_raw};
use crate::encoding::parseerror::ParseError;
use crate::encoding::tools::ExtendFromSlice;
use crate::encoding::varint::{mix_bit_u32, num_encode_zigzag_i64, push_u32, push_u64, push_usize, strip_bit_usize_2};

pub(crate) fn write_cg_aa<R: ExtendFromSlice>(result: &mut R, write_parents: bool, span: AgentSpan,
                          agent_map: &mut WriteMap, persist: bool, aa: &AgentAssignment) {
    // We only write the parents info if parents is non-trivial.

    // Its rare, but possible for the agent assignment sequence to jump around a little.
    // This can happen when:
    // - The sequence numbers are shared with other documents, and hence the seqs are sparse
    // - Or the same agent made concurrent changes to multiple branches. The operations may
    //   be reordered to any order which obeys the time dag's partial order.

    let mapped_agent = agent_map.map_mut(&aa.client_data, span.agent, persist);
    let delta = agent_map.seq_delta(span.agent, span.seq_range, persist);

    // I tried adding an extra bit field to mark len != 1 - so we can skip encoding the
    // length. But in all the data sets I've looked at, len is so rarely 1 that it increased
    // filesize.
    let has_jump = delta != 0;

    let mut write_n = |mapped_agent: u32, is_known: bool| {
        let mut n = mix_bit_u32(mapped_agent, has_jump);
        n = mix_bit_u32(n, is_known);
        n = mix_bit_u32(n, write_parents);
        push_u32(result, n);
    };

    match mapped_agent {
        Ok(mapped_agent) => {
            // Agent is already known in the file. Just use its mapped ID.
            write_n(mapped_agent, true);
        }
        Err(uuid) => {
            write_n(0, false);
            result.extend_from_slice(uuid.as_bytes());
        }
    }

    push_usize(result, span.len());

    if has_jump {
        push_u64(result, num_encode_zigzag_i64(delta as i64));
    }
}


pub(crate) fn write_cg_entry<R: ExtendFromSlice>(result: &mut R, data: &CGEntry, write_map: &mut WriteMap,
                             persist: bool, aa: &AgentAssignment) {
    debug_assert_ne!(data.span.agent, AgentId::MAX, "Internal consistency error: ROOT showing up");
    let write_parents = !data.parents_are_trivial()
        || data.start == 0 // Guard to prevent underflow
        || !write_map.txn_map_has(data.start - 1);

    // Keep the txn map up to date. This is only needed for parents, and it maps from local time
    // values -> output time values (the order in the file). This lets the file be ordered
    // differently from the local time.
    let next_output_time = write_map.output_len;

    // println!("Write CG entry {:?} write_parents: {write_parents} next_time {next_output_time}", data);
    // dbg!(&write_map);

    if persist {
        // This is a bit of an inefficient API. Might be better to pass start / len.
        write_map.insert_known(data.time_span(), next_output_time);
    }

    // We always write the agent assignment info.
    write_cg_aa(result, write_parents, data.span, write_map, persist, aa);

    // And optionally write parents info.
    // Write the parents, if it makes sense to do so.
    if write_parents {
        write_parents_raw(result, data.parents.as_ref(), next_output_time, persist, write_map, aa);
    }
}

fn read_cg_aa(reader: &mut BufParser, persist: bool, aa: &mut AgentAssignment, agent_map: &mut ReadAgentMap)
              -> Result<(bool, AgentSpan), ParseError>
{
    // Bits are:
    // has_parents
    // is_known
    // delta != 0 (has_jump)
    // (mapped agent)

    // dbg!(reader.0);
    let mut n = reader.next_usize()?;

    let has_parents = strip_bit_usize_2(&mut n);
    let is_known = strip_bit_usize_2(&mut n);
    let has_jump = strip_bit_usize_2(&mut n);
    let mapped_agent = n;

    let (agent, last_seq, idx) = if !is_known {
        if mapped_agent != 0 { return Err(ParseError::GenericInvalidData); }
        let agent_uuid = reader.next_uuid()?;
        let agent = aa.get_or_create_agent_id_inner(agent_uuid);
        let idx = agent_map.len();
        if persist {
            agent_map.push((agent, 0));
        }
        (agent, 0, idx)
    } else {
        let entry = *agent_map.get(mapped_agent).ok_or(ParseError::InvalidLength)?;
        (entry.0, entry.1, mapped_agent)
    };

    let len = reader.next_usize()?;
    // Every entry assigns at least one version.
    if len == 0 { return Err(ParseError::InvalidLength); }

    let jump = if has_jump {
        reader.next_zigzag_isize()?
    } else { 0 };

    let start = isize_try_add(last_seq, jump)
        .ok_or(ParseError::GenericInvalidData)?;
    let end = start.checked_add(len).ok_or(ParseError::InvalidLength)?;

    if persist {
        agent_map[idx].1 = end;
    }

    Ok((has_parents, AgentSpan {
        agent,
        seq_range: (start..end).into(),
    }))
}

fn isize_try_add(x: usize, y: isize) -> Option<usize> {
    let result = (x as i128) + (y as i128);

    if result < 0 || result > usize::MAX as i128 { None }
    else { Some(result as usize) }
}

/// NOTE: This does not put the returned data into the causal graph, or update read_map's txn_map.
fn read_raw(reader: &mut BufParser, persist: bool, aa: &mut AgentAssignment, next_file_time: LV, read_map: &mut ReadMap) -> Result<(Frontier, AgentSpan), ParseError> {
    // First we have agent assignment, then optional parents.
    let (has_parents, span) = read_cg_aa(reader, persist, aa, &mut read_map.agent_map)?;

    let parents = if has_parents {
        read_parents_raw(reader, persist, aa, next_file_time, read_map)?
    } else {
        let last_time = read_map.last_time().ok_or(ParseError::GenericInvalidData)?;
        Frontier::new_1(last_time)
    };

    Ok((parents, span))
}

/// Parents read from the wire must form a valid frontier: no parent may be an ancestor of another.
/// The graph assumes this when it links the new entry to its parents.
fn check_parents_are_frontier(cg: &CausalGraph, parents: &Frontier) -> Result<(), ParseError> {
    if parents.len() >= 2 && cg.graph.find_dominators(parents.as_ref()) != *parents {
        return Err(ParseError::GenericInvalidData);
    }
    Ok(())
}

/// Read a CG entry and save it in the causal graph.
///
/// On success, returns the new CG entry read. Note: the new entry's contents might not be
/// contiguous in the causal graph.
pub(crate) fn read_cg_entry_into_cg_nonoverlapping(reader: &mut BufParser, persist: bool, cg: &mut CausalGraph, read_map: &mut ReadMap) -> Result<CGEntry, ParseError> {
    let next_file_time = read_map.len();
    let (parents, span) = read_raw(reader, persist, &mut cg.agent_assignment, next_file_time, read_map)?;
    check_parents_are_frontier(cg, &parents)?;
    let merged_span = cg.merge_and_assign_nonoverlapping(parents.as_ref(), span);

    if persist {
        read_map.txn_map.push(KVPair(next_file_time, merged_span));
    }

    Ok(CGEntry {
        start: merged_span.start,
        parents,
        span
    })
}

pub(crate) fn read_cg_entry_into_cg(reader: &mut BufParser, persist: bool, cg: &mut CausalGraph, read_map: &mut ReadMap) -> Result<DTRange, ParseError> {
    let (parents, span) = read_raw(
        reader, persist, &mut cg.agent_assignment, read_map.len(), read_map,
    )?;
    check_parents_are_frontier(cg, &parents)?;
    Ok(append_entry(cg, parents, span, persist.then_some(read_map)))
}

fn append_entry(
    cg: &mut CausalGraph,
    parents: Frontier,
    span: AgentSpan,
    file: Option<&mut ReadMap>,
) -> DTRange {
    let merged_span = cg.merge_and_assign(parents.as_ref(), span);

    if let Some(read_map) = file {
        let mut next_file_lv = read_map.len();
        if merged_span.len() == span.len() {
            // This is the normal case. We read the entire entry.
            read_map.txn_map.push(KVPair(next_file_lv, merged_span));
        } else {
            // The file contained some data which is already in the causal graph. We need to read
            // the versions back out of CG to populate read_map, so those versions can be referenced
            // by future edits in the file / data set.
            //
            // We already know the timespan for merged_span - so I could use that and just query the
            // rest. But eh. This is smaller and should be just as performant.
            let client_data = &cg.agent_assignment.client_data[span.agent as usize];
            for KVPair(_, time) in client_data.lv_for_seq.iter_range(span.seq_range) {
                read_map.txn_map.push(KVPair(next_file_lv, time));
                next_file_lv += time.len();
            }
        }
    }

    merged_span
}

pub(crate) fn write_cg_entry_iter<I: Iterator<Item=CGEntry>, R: ExtendFromSlice>(result: &mut R, iter: I, write_map: &mut WriteMap, cg: &CausalGraph) {
    // let mut last_seq_for_agent: LastSeqForAgent = bumpvec![in bump; 0; client_data.len()];
    Merger::new(|entry: CGEntry, _| {
        write_cg_entry(result, &entry, write_map, true, &cg.agent_assignment);
        // write_agent_assignment_span(&mut result, None, span, map, true, client_data);
    }).flush_iter(iter);
}

impl CausalGraph {
    /// Check a complete export before merge can discard a repeated run's parents.
    pub(crate) fn from_checkpoint(bytes: &[u8]) -> Result<Self, ParseError> {
        let mut graph = Self::new();
        let mut file = ReadMap::new();
        let mut input = BufParser(bytes);
        while !input.is_empty() {
            let offset = file.len();
            let (parents, span) = read_raw(
                &mut input, true, &mut graph.agent_assignment, offset, &mut file,
            )?;
            check_parents_are_frontier(&graph, &parents)?;
            offset
                .checked_add(span.len())
                .ok_or(ParseError::InvalidLength)?;
            let client = &graph.agent_assignment.client_data[span.agent as usize];
            if client.name.is_nil() {
                return Err(ParseError::GenericInvalidData);
            }

            // A run is a chain. Every overlap must be a prefix, including when
            // an earlier delivery split the chain around concurrent operations.
            let mut next = span.seq_range.start;
            let mut expected = parents.clone();
            for KVPair(seq, versions) in client.lv_for_seq.iter_range(span.seq_range) {
                if seq != next {
                    return Err(ParseError::ConflictingOperation);
                }
                for entry in graph.graph.iter_range(versions) {
                    if entry.parents != expected {
                        return Err(ParseError::ConflictingOperation);
                    }
                    expected = Frontier::new_1(entry.span.last());
                }
                next += versions.len();
            }
            append_entry(&mut graph, parents, span, Some(&mut file));
        }
        Ok(graph)
    }

    // TODO: Consider making a variant of this function which takes a to_version as well. Currently
    // this just serializes everything from frontier -> current version.
    pub fn serialize_changes_since(&self, frontier: &[LV]) -> Vec<u8> {
        let mut msg = vec![];
        let mut write_map = WriteMap::with_capacity_from(&self.agent_assignment.client_data);
        for range in self.diff_since(frontier) {
            let iter = self.iter_range(range);
            write_cg_entry_iter(&mut msg, iter, &mut write_map, self);
        }

        msg
    }

    pub fn merge_serialized_changes(&mut self, msg: &[u8]) -> Result<DTRange, ParseError> {
        self.merge_serialized_changes2(msg).map(|(range, _map)| range)
    }
    
    /// Merges changes serialized by [serialize_changes_since](Self::serialize_changes_since). On
    /// error, nothing is merged: the graph is rolled back to its state before the call.
    pub fn merge_serialized_changes2(&mut self, msg: &[u8]) -> Result<(DTRange, ReadMap), ParseError> {
        let mut read_map = ReadMap::new();
        let mut buf = BufParser(msg);

        let checkpoint = self.checkpoint();
        let start = self.len();
        while !buf.is_empty() {
            if let Err(e) = read_cg_entry_into_cg(&mut buf, true, self, &mut read_map) {
                self.rollback(checkpoint);
                return Err(e);
            }
        }

        Ok((
            (start..self.len()).into(),
            read_map,
       ))
    }
}


#[cfg(test)]
mod test {
    use uuid::Uuid;
    use crate::CausalGraph;

    fn check_merges_into_subset(mut dest: CausalGraph, from_cg: &CausalGraph) {
        let serialized = from_cg.serialize_changes_since(&[]);

        let range = dest.merge_serialized_changes(serialized.as_slice()).unwrap();

        assert_eq!(from_cg, &dest);
        assert_eq!(range, (0..from_cg.len()).into());

        // Merging is idempotent.
        let range = dest.merge_serialized_changes(serialized.as_slice()).unwrap();
        assert_eq!(from_cg, &dest);
        assert!(range.is_empty());
    }

    fn check_round_trips(cg: &CausalGraph) {
        check_merges_into_subset(CausalGraph::new(), cg);
    }

    #[test]
    fn test_cg_roundtrip() {
        let mut cg = CausalGraph::new();
        check_round_trips(&cg);

        cg.get_or_create_agent_id(Uuid::from_u128(0xA));
        cg.get_or_create_agent_id(Uuid::from_u128(0xB));
        cg.assign_local_op(0, 123);
        cg.assign_local_op(1, 5);
        cg.assign_local_op(0, 10);
        check_round_trips(&cg);

        let mut cg2 = CausalGraph::new();
        // The agents are swapped.
        cg2.get_or_create_agent_id(Uuid::from_u128(0xB));
        cg2.get_or_create_agent_id(Uuid::from_u128(0xA));
        check_merges_into_subset(cg2, &cg);
    }

    /// A causal graph with three agents, concurrent branches and a merge, so serialized changes
    /// contain unknown agents, known (mapped) agents, seq jumps, and local and foreign parents.
    fn branchy_cg() -> CausalGraph {
        let mut cg = CausalGraph::new();
        let a = cg.get_or_create_agent_id(Uuid::from_u128(0xA));
        let b = cg.get_or_create_agent_id(Uuid::from_u128(0xB));
        let c = cg.get_or_create_agent_id(Uuid::from_u128(0xC));
        cg.assign_span(a, &[], (0..3).into()); // 0..3
        cg.assign_span(b, &[], (3..5).into()); // 3..5
        cg.assign_span(c, &[2], (5..9).into()); // 5..9
        cg.assign_span(a, &[4, 8], (9..11).into()); // 9..11
        cg.assign_span(b, &[4], (11..12).into()); // 11..12
        cg.assign_span(c, &[10, 11], (12..14).into()); // 12..14
        cg
    }

    #[test]
    fn corrupted_bytes_return_parse_error_instead_of_panicking() {
        // merge_serialized_changes reads bytes from the network, so it must return a ParseError
        // for malformed input rather than panic.
        let source = branchy_cg();
        let good_bytes = source.serialize_changes_since(&[]);
        let partial_bytes = source.serialize_changes_since(&[4]);

        // Merge into an empty graph, and into one which already has some of the changes (so the
        // merge goes through the partially-known path).
        let mut prefix = CausalGraph::new();
        let a = prefix.get_or_create_agent_id(Uuid::from_u128(0xA));
        let b = prefix.get_or_create_agent_id(Uuid::from_u128(0xB));
        prefix.assign_span(a, &[], (0..3).into());
        prefix.assign_span(b, &[], (3..5).into());

        let mut found_an_error_case = false;
        for bytes in [&good_bytes, &partial_bytes] {
            for i in 0..=bytes.len() {
                for &byte in &[0u8, 1, 2, 3, 4, 5, 6, 7, 8, 0x40, 0x7f, 0x80, 0xff] {
                    let mut inserted = bytes.clone();
                    inserted.splice(i..i, [byte]);
                    let mut replaced = bytes.clone();
                    if i < replaced.len() { replaced[i] = byte; }

                    for corrupted in [&inserted, &replaced] {
                        for dest in [&CausalGraph::new(), &prefix] {
                            let result = std::panic::catch_unwind(|| {
                                let mut cg = dest.clone();
                                let r = cg.merge_serialized_changes(corrupted);
                                (cg, r)
                            });
                            assert!(result.is_ok(), "merge_serialized_changes panicked at position {i} with byte {byte}: {corrupted:?}");

                            if let Ok((cg, Err(_))) = result {
                                found_an_error_case = true;
                                // A failed merge leaves the graph as it was.
                                assert_eq!(format!("{cg:?}"), format!("{dest:?}"), "merge_serialized_changes did not roll back at position {i} with byte {byte}");
                            }
                        }
                    }
                }
            }
        }

        assert!(found_an_error_case);
    }
}
