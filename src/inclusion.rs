use std::collections::BTreeMap;

use crate::causalgraph::graph::GraphEntrySimple;
use crate::list::operation::ListOpKind;
use crate::rev_range::RangeRev;
use crate::rle::{HasLength, SplitableSpanHelpers, intersect, zip};
use crate::set::SerializedSetOp;
use crate::unicount;
use crate::{
    CRDTKind, CausalGraph, CreateValue, KVPair, ParseError, Primitive, RemoteVersion,
    SerializedOpsOwned, Uuid,
};

/// A complete export with one unambiguous operation for each graph version.
struct History<'a> {
    graph: CausalGraph,
    writers: BTreeMap<Uuid, Vec<Run<'a>>>,
}

type Run<'a> = KVPair<(GraphEntrySimple, Body<'a>)>;
type Bodies<'a> = BTreeMap<Uuid, Vec<KVPair<Body<'a>>>>;

#[derive(Clone, PartialEq, Eq)]
enum Body<'a> {
    Map(RemoteVersion, &'a str, &'a CreateValue),
    Add(RemoteVersion, &'a Primitive),
    Remove(RemoteVersion, &'a Primitive, Vec<RemoteVersion>),
    Text(RemoteVersion, ListOpKind, RangeRev, Option<&'a str>),
}

impl Body<'_> {
    fn agrees(&self, other: &Self) -> bool {
        // Once aligned, a singleton delete has just one position. RangeRev
        // already compares longer deletes by direction. Inserts retain their
        // direction even for one scalar, and NotNan equates signed zeros.
        fn exact(body: &Body<'_>) -> Option<bool> {
            match *body {
                Body::Text(_, ListOpKind::Del, ..) => None,
                Body::Text(_, ListOpKind::Ins, location, _) => Some(location.fwd),
                Body::Map(_, _, CreateValue::Primitive(value))
                | Body::Add(_, value)
                | Body::Remove(_, value, _) => {
                    if let Primitive::F64(number) = value {
                        Some(number.is_sign_negative())
                    } else {
                        None
                    }
                }
                Body::Map(_, _, CreateValue::NewCRDT(_)) => None,
            }
        }
        self == other && exact(self) == exact(other)
    }
}

impl HasLength for Body<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Map(..) | Self::Add(..) | Self::Remove(..) => 1,
            Self::Text(_, _, location, _) => location.len(),
        }
    }
}

impl SplitableSpanHelpers for Body<'_> {
    fn truncate_h(&mut self, at: usize) -> Self {
        let Self::Text(target, kind, location, content) = self else {
            unreachable!("only text operations span multiple sequences");
        };
        let rest = content.as_mut().map(|text| {
            let (prefix, suffix) = unicount::split_at_char(text, at);
            *text = prefix;
            suffix
        });
        Self::Text(
            *target,
            *kind,
            location.truncate_tagged_span(*kind, at),
            rest,
        )
    }
}

impl SerializedOpsOwned {
    /// Does this full export include every operation in `required`, even overwritten ones?
    ///
    /// Supply two complete exports from [`crate::Frontier::root`], before applying either.
    /// Compatible histories with missing operations return `Ok(false)`.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError::ConflictingOperation`] for inconsistent uses of a writer and
    /// sequence, and a parse error for missing parents, incomplete bodies or invalid ranges.
    pub fn includes(&self, required: &Self) -> Result<bool, ParseError> {
        let stored = History::new(self)?;
        let required = History::new(required)?;
        let mut matched = 0;
        // Keep checking after a gap. A later overlap can still contain a conflict.
        for (writer, expected) in required.writers {
            let Some(actual) = stored.writers.get(&writer) else {
                continue;
            };
            let shared = intersect::rle_intersect(actual.iter().cloned(), expected.into_iter());
            for (KVPair(_, (left, a)), KVPair(_, (right, b))) in shared {
                let parents = right.parents.into_iter().map(|version| {
                    required
                        .graph
                        .agent_assignment
                        .local_to_remote_version(version)
                });
                let mapped = stored
                    .graph
                    .agent_assignment
                    .try_remote_to_local_frontier(parents);
                if !a.agrees(&b) || mapped.as_ref() != Ok(&left.parents) {
                    return Err(ParseError::ConflictingOperation);
                }
                matched += left.len();
            }
        }
        Ok(matched == required.graph.len())
    }
}

impl<'a> History<'a> {
    fn bodies(ops: &'a SerializedOpsOwned) -> Result<Bodies<'a>, ParseError> {
        let mut bodies = Bodies::new();
        let mut add = |id: RemoteVersion, body: Body<'a>| {
            let start = usize::try_from(id.1).map_err(|_| ParseError::InvalidLength)?;
            start
                .checked_add(body.len())
                .ok_or(ParseError::InvalidLength)?;
            bodies.entry(id.0).or_default().push(KVPair(start, body));
            Ok::<_, ParseError>(())
        };

        for (target, id, key, value) in &ops.map_ops {
            add(*id, Body::Map(*target, key, value))?;
        }
        for (target, id, op) in &ops.set_ops {
            let body = match op {
                SerializedSetOp::Add { value } => Body::Add(*target, value),
                SerializedSetOp::Remove { value, tags } => {
                    let mut tags = tags.clone();
                    tags.sort_unstable_by_key(|tag| (tag.0, tag.1));
                    if tags.windows(2).any(|pair| pair[0] == pair[1]) {
                        return Err(ParseError::InvalidContent);
                    }
                    Body::Remove(*target, value, tags)
                }
            };
            add(*id, body)?;
        }
        let inserts = std::str::from_utf8(&ops.text_context.ins_content)
            .map_err(|_| ParseError::InvalidUTF8)?;
        let deletes = std::str::from_utf8(&ops.text_context.del_content)
            .map_err(|_| ParseError::InvalidUTF8)?;
        for (target, id, op) in &ops.text_ops {
            if op.start() >= op.end() || op.end() > isize::MAX as usize {
                return Err(ParseError::InvalidLength);
            }
            let content = if let Some(bytes) = op.content_pos {
                let context = match op.kind {
                    ListOpKind::Ins => inserts,
                    ListOpKind::Del => deletes,
                };
                let text = context
                    .get(bytes.start..bytes.end)
                    .ok_or(ParseError::InvalidContent)?;
                if unicount::count_chars(text) != op.len() {
                    return Err(ParseError::InvalidContent);
                }
                Some(text)
            } else if op.kind == ListOpKind::Ins {
                return Err(ParseError::InvalidContent);
            } else {
                None
            };
            add(*id, Body::Text(*target, op.kind, op.loc, content))?;
        }
        Ok(bodies)
    }

    fn new(ops: &'a SerializedOpsOwned) -> Result<Self, ParseError> {
        let graph = CausalGraph::from_checkpoint(&ops.cg_changes)?;
        let mut bodies = Self::bodies(ops)?;
        let mut writers = BTreeMap::new();
        for client in &graph.agent_assignment.client_data {
            let mut ops = bodies.remove(&client.name).ok_or(ParseError::DataMissing)?;
            ops.sort_unstable_by_key(|pair| pair.0);
            // Map replay is idempotent. Text and set bodies are appended on import.
            ops.dedup_by(|a, b| a.0 == b.0 && matches!(a.1, Body::Map(..)) && a.1.agrees(&b.1));
            if ops.windows(2).any(|pair| pair[0].range().end > pair[1].0) {
                return Err(ParseError::ConflictingOperation);
            }
            // The zip ends with its shorter input. Require identical coverage,
            // including the tail, before accepting the aligned runs.
            let assigned: usize = client.lv_for_seq.iter().map(HasLength::len).sum();
            let supplied: usize = ops.iter().map(HasLength::len).sum();
            if assigned != supplied {
                return Err(ParseError::DataMissing);
            }
            let mut runs = Vec::with_capacity(ops.len());
            let assignments = client.lv_for_seq.iter().flat_map(|KVPair(seq, versions)| {
                graph
                    .graph
                    .iter_range(*versions)
                    .map(move |entry| KVPair(seq + (entry.span.start - versions.start), entry))
            });
            let aligned = zip::rle_zip(assignments, ops.into_iter());
            for (KVPair(seq, entry), KVPair(start, body)) in aligned {
                if seq != start {
                    return Err(ParseError::DataMissing);
                }
                runs.push(KVPair(seq, (entry, body)));
            }
            writers.insert(client.name, runs);
        }
        if !bodies.is_empty() {
            return Err(ParseError::DataMissing);
        }
        let history = Self { graph, writers };
        for KVPair(_, (entry, body)) in history.writers.values().flatten() {
            let (target, kind) = match body {
                Body::Map(target, ..) if *target == RemoteVersion(Uuid::nil(), 0) => continue,
                Body::Map(target, ..) => (*target, CRDTKind::Map),
                Body::Text(target, ..) => (*target, CRDTKind::Text),
                Body::Add(target, ..) => (*target, CRDTKind::Set),
                Body::Remove(target, value, tags) => {
                    for tag in tags {
                        if history.ancestor(*tag, entry)? != &Body::Add(*target, value) {
                            return Err(ParseError::InvalidContent);
                        }
                    }
                    (*target, CRDTKind::Set)
                }
            };
            let Body::Map(_, _, CreateValue::NewCRDT(actual)) = history.ancestor(target, entry)?
            else {
                return Err(ParseError::InvalidContent);
            };
            if *actual != kind {
                return Err(ParseError::InvalidContent);
            }
        }
        Ok(history)
    }

    fn ancestor(
        &self,
        id: RemoteVersion,
        child: &GraphEntrySimple,
    ) -> Result<&Body<'a>, ParseError> {
        let runs = self.writers.get(&id.0).ok_or(ParseError::DataMissing)?;
        let seq = usize::try_from(id.1).map_err(|_| ParseError::InvalidLength)?;
        let index = runs
            .binary_search_by_key(&seq, |run| run.0)
            .map_err(|_| ParseError::DataMissing)?;
        let KVPair(_, (entry, body)) = &runs[index];
        if !self
            .graph
            .graph
            .frontier_contains_version(child.parents.as_ref(), entry.span.start)
        {
            return Err(ParseError::InvalidContent);
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests;
