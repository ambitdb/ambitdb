//! Things (nodes) and connections (edges), packed for fast walking.
//!
//! Each thing gets a number. For every thing, the connections leaving it sit side by side in
//! one array (`out`), and the connections arriving at it sit side by side in another (`inc`).
//! Following a connection is then a read from memory, not a lookup. This layout is called
//! compressed sparse row (CSR).
//!
//! Every part of the graph is a [`Col`]: a plain array that is either built in memory (from
//! CSV) or read straight from a memory-mapped `.ambit` file (see [`crate::format`]).

use std::path::Path;

use crate::col::Col;
use crate::hash::FxHashMap as HashMap;
use crate::time::{parse_date, NEVER_END, NEVER_START};

pub type NodeId = u32;
pub type EdgeId = u32;

/// Gives each distinct label (a type, a kind, an attribute name) a small number.
#[derive(Default)]
pub struct Interner {
    ids: HashMap<String, u16>,
    names: Vec<String>,
}

impl Interner {
    pub fn intern(&mut self, s: &str) -> Result<u16, String> {
        if let Some(&id) = self.ids.get(s) {
            return Ok(id);
        }
        let id = u16::try_from(self.names.len())
            .map_err(|_| "too many distinct labels (the limit is 65,535)".to_string())?;
        self.names.push(s.to_string());
        self.ids.insert(s.to_string(), id);
        Ok(id)
    }

    pub fn get(&self, s: &str) -> Option<u16> {
        self.ids.get(s).copied()
    }

    pub fn name(&self, id: u16) -> &str {
        &self.names[id as usize]
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
}

/// For each node, the ids of its edges in one contiguous slice.
pub struct Csr {
    pub offsets: Col<u32>,
    pub edges: Col<u32>,
}

impl Csr {
    /// `owner[e]` is the node that edge `e` belongs to (its source for `out`, its target for `inc`).
    fn build(node_count: usize, owner: &[NodeId]) -> Csr {
        let mut offsets = vec![0u32; node_count + 1];
        for &n in owner {
            offsets[n as usize + 1] += 1;
        }
        for i in 0..node_count {
            offsets[i + 1] += offsets[i];
        }
        let mut next = offsets.clone();
        let mut edges = vec![0; owner.len()];
        for (e, &n) in owner.iter().enumerate() {
            let slot = &mut next[n as usize];
            edges[*slot as usize] = e as EdgeId;
            *slot += 1;
        }
        Csr {
            offsets: offsets.into(),
            edges: edges.into(),
        }
    }

    #[inline]
    pub fn of(&self, n: NodeId) -> &[EdgeId] {
        let n = n as usize;
        &self.edges[self.offsets[n] as usize..self.offsets[n + 1] as usize]
    }
}

/// Text stored back to back, with each item a (start, end) byte range.
#[derive(Default)]
pub struct Strings {
    pub spans: Col<u64>,
    pub bytes: Col<u8>,
}

impl Strings {
    #[inline]
    pub fn get(&self, i: usize) -> &str {
        let (s, e) = (self.spans[2 * i] as usize, self.spans[2 * i + 1] as usize);
        std::str::from_utf8(&self.bytes[s..e]).unwrap_or("<invalid text>")
    }
}

/// Sparse attributes: rows sorted by owner (a node or edge id), each with an attribute id and a
/// text value. Most things have no attributes, so this costs nothing for them.
#[derive(Default)]
pub struct Attrs {
    pub owner: Col<u32>,
    pub attr: Col<u16>,
    pub values: Strings,
}

impl Attrs {
    pub fn get(&self, owner: u32, attr: u16) -> Option<&str> {
        let mut i = self.owner.partition_point(|&o| o < owner);
        while i < self.owner.len() && self.owner[i] == owner {
            if self.attr[i] == attr {
                return Some(self.values.get(i));
            }
            i += 1;
        }
        None
    }

    /// Every (attribute, value) row of one owner.
    pub fn all(&self, owner: u32) -> Vec<(u16, &str)> {
        let mut i = self.owner.partition_point(|&o| o < owner);
        let mut out = Vec::new();
        while i < self.owner.len() && self.owner[i] == owner {
            out.push((self.attr[i], self.values.get(i)));
            i += 1;
        }
        out
    }

    pub fn len(&self) -> usize {
        self.owner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.owner.is_empty()
    }
}

/// A graph: a packed base (built in memory or mapped from a `.ambit` file) plus a small
/// in-memory overlay of changes not yet compacted into the base (see [`crate::log`]).
///
/// Node numbers `0..base_nodes` are base things and higher numbers are things added later; the
/// same goes for edges. Read the graph through the methods, which combine base and overlay.
pub struct Graph {
    pub(crate) node_type: Col<u16>,
    /// Ids, then names, in one text store: entry `n` is node `n`'s id, entry `N + n` its name.
    pub(crate) text: Strings,
    /// Node numbers sorted by id, for finding a thing by id with a binary search.
    pub(crate) key_order: Col<u32>,
    pub(crate) node_attrs: Attrs,

    pub(crate) edge_from: Col<u32>,
    pub(crate) edge_to: Col<u32>,
    pub(crate) edge_kind: Col<u16>,
    pub(crate) edge_start: Col<i32>,
    pub(crate) edge_end: Col<i32>,
    pub(crate) edge_attrs: Attrs,

    pub(crate) out: Csr,
    pub(crate) inc: Csr,

    pub types: Interner,
    pub kinds: Interner,
    pub attrs: Interner,

    /// Edges dropped at load because one end is not a known thing.
    pub skipped_edges: u64,
    /// Identifies this base, so a change log is only replayed onto the base it was written for.
    pub base_id: u64,

    pub(crate) delta: Delta,
}

/// Changes on top of the base, kept in memory.
#[derive(Default)]
pub(crate) struct Delta {
    node_type: Vec<u16>,
    keys: Vec<String>,
    names: Vec<String>,
    key_index: HashMap<String, NodeId>,
    node_attrs: HashMap<NodeId, Vec<(u16, String)>>,

    edge_from: Vec<NodeId>,
    edge_to: Vec<NodeId>,
    edge_kind: Vec<u16>,
    edge_start: Vec<i32>,
    edge_end: Vec<i32>,
    edge_attrs: HashMap<EdgeId, Vec<(u16, String)>>,

    /// New edges leaving or arriving at any thing, base or new.
    extra_out: HashMap<NodeId, Vec<EdgeId>>,
    extra_in: HashMap<NodeId, Vec<EdgeId>>,
    /// End days set on base edges after the base was written.
    ended: HashMap<EdgeId, i32>,
    /// How many changes were applied.
    pub(crate) changes: usize,
    /// A problem found while reading the change log, worth telling the user about.
    pub(crate) warning: Option<String>,
}

impl Delta {
    pub(crate) fn is_empty(&self) -> bool {
        self.changes == 0
    }
}

const NO_EDGES: &[EdgeId] = &[];

impl Graph {
    pub fn node_count(&self) -> usize {
        self.node_type.len() + self.delta.node_type.len()
    }

    pub fn edge_count(&self) -> usize {
        self.edge_from.len() + self.delta.edge_from.len()
    }

    /// Changes applied on top of the base that a `compact` would fold in.
    pub fn pending_changes(&self) -> usize {
        self.delta.changes
    }

    /// A problem found while reading the change log, if any.
    pub fn log_warning(&self) -> Option<&str> {
        self.delta.warning.as_deref()
    }

    #[inline]
    fn base_nodes(&self) -> usize {
        self.node_type.len()
    }

    #[inline]
    fn base_edges(&self) -> usize {
        self.edge_from.len()
    }

    #[inline]
    pub fn node_type(&self, n: NodeId) -> u16 {
        let i = n as usize;
        match i.checked_sub(self.base_nodes()) {
            None => self.node_type[i],
            Some(d) => self.delta.node_type[d],
        }
    }

    #[inline]
    pub fn edge_from(&self, e: EdgeId) -> NodeId {
        let i = e as usize;
        match i.checked_sub(self.base_edges()) {
            None => self.edge_from[i],
            Some(d) => self.delta.edge_from[d],
        }
    }

    #[inline]
    pub fn edge_to(&self, e: EdgeId) -> NodeId {
        let i = e as usize;
        match i.checked_sub(self.base_edges()) {
            None => self.edge_to[i],
            Some(d) => self.delta.edge_to[d],
        }
    }

    #[inline]
    pub fn edge_kind(&self, e: EdgeId) -> u16 {
        let i = e as usize;
        match i.checked_sub(self.base_edges()) {
            None => self.edge_kind[i],
            Some(d) => self.delta.edge_kind[d],
        }
    }

    #[inline]
    pub fn edge_start(&self, e: EdgeId) -> i32 {
        let i = e as usize;
        match i.checked_sub(self.base_edges()) {
            None => self.edge_start[i],
            Some(d) => self.delta.edge_start[d],
        }
    }

    /// The first day the connection no longer exists (`NEVER_END` while it still does).
    #[inline]
    pub fn edge_end(&self, e: EdgeId) -> i32 {
        let i = e as usize;
        match i.checked_sub(self.base_edges()) {
            None if self.delta.ended.is_empty() => self.edge_end[i],
            None => self
                .delta
                .ended
                .get(&e)
                .copied()
                .unwrap_or(self.edge_end[i]),
            Some(d) => self.delta.edge_end[d],
        }
    }

    /// Edges leaving `n`: the base ones, then any added later.
    #[inline]
    pub fn out_edges(&self, n: NodeId) -> (&[EdgeId], &[EdgeId]) {
        self.adjacent(&self.out, &self.delta.extra_out, n)
    }

    /// Edges arriving at `n`: the base ones, then any added later.
    #[inline]
    pub fn in_edges(&self, n: NodeId) -> (&[EdgeId], &[EdgeId]) {
        self.adjacent(&self.inc, &self.delta.extra_in, n)
    }

    #[inline]
    fn adjacent<'a>(
        &'a self,
        csr: &'a Csr,
        extra: &'a HashMap<NodeId, Vec<EdgeId>>,
        n: NodeId,
    ) -> (&'a [EdgeId], &'a [EdgeId]) {
        let base = if (n as usize) < self.base_nodes() {
            csr.of(n)
        } else {
            NO_EDGES
        };
        let added = if extra.is_empty() {
            NO_EDGES
        } else {
            extra.get(&n).map_or(NO_EDGES, Vec::as_slice)
        };
        (base, added)
    }

    /// The thing's id, as given in the data.
    pub fn key(&self, n: NodeId) -> &str {
        let i = n as usize;
        match i.checked_sub(self.base_nodes()) {
            None => self.text.get(i),
            Some(d) => &self.delta.keys[d],
        }
    }

    /// The thing's display name (its id when no name was given).
    pub fn name(&self, n: NodeId) -> &str {
        let i = n as usize;
        match i.checked_sub(self.base_nodes()) {
            None => self.text.get(self.base_nodes() + i),
            Some(d) => &self.delta.names[d],
        }
    }

    pub fn node_attr(&self, n: NodeId, attr: u16) -> Option<&str> {
        if (n as usize) < self.base_nodes() {
            self.node_attrs.get(n, attr)
        } else {
            lookup(self.delta.node_attrs.get(&n), attr)
        }
    }

    pub fn edge_attr(&self, e: EdgeId, attr: u16) -> Option<&str> {
        if (e as usize) < self.base_edges() {
            self.edge_attrs.get(e, attr)
        } else {
            lookup(self.delta.edge_attrs.get(&e), attr)
        }
    }

    /// Every attribute of a thing, as (attribute id, value).
    pub fn node_attrs_of(&self, n: NodeId) -> Vec<(u16, &str)> {
        if (n as usize) < self.base_nodes() {
            self.node_attrs.all(n)
        } else {
            self.delta.node_attrs.get(&n).map_or(Vec::new(), |v| {
                v.iter().map(|(a, s)| (*a, s.as_str())).collect()
            })
        }
    }

    /// Every attribute of a connection, as (attribute id, value).
    pub fn edge_attrs_of(&self, e: EdgeId) -> Vec<(u16, &str)> {
        if (e as usize) < self.base_edges() {
            self.edge_attrs.all(e)
        } else {
            self.delta.edge_attrs.get(&e).map_or(Vec::new(), |v| {
                v.iter().map(|(a, s)| (*a, s.as_str())).collect()
            })
        }
    }

    pub fn type_name(&self, n: NodeId) -> &str {
        self.types.name(self.node_type(n))
    }

    pub fn kind_name(&self, e: EdgeId) -> &str {
        self.kinds.name(self.edge_kind(e))
    }

    /// Finds a thing by its exact id.
    pub fn find_key(&self, s: &str) -> Option<NodeId> {
        let i = self
            .key_order
            .partition_point(|&n| self.text.get(n as usize) < s);
        if i < self.key_order.len() && self.text.get(self.key_order[i] as usize) == s {
            return Some(self.key_order[i]);
        }
        self.delta.key_index.get(s).copied()
    }

    /// Finds a thing by its id, or else by its exact display name.
    pub fn find(&self, s: &str) -> Result<NodeId, String> {
        if let Some(n) = self.find_key(s) {
            return Ok(n);
        }
        let matches: Vec<NodeId> = (0..self.node_count() as NodeId)
            .filter(|&n| self.name(n) == s)
            .collect();
        match matches.len() {
            0 => Err(format!("no thing has the id or name '{s}'")),
            1 => Ok(matches[0]),
            _ => {
                let ids: Vec<&str> = matches.iter().take(5).map(|&n| self.key(n)).collect();
                Err(format!(
                    "{} things are named '{s}'; use an id instead, for example: {}",
                    matches.len(),
                    ids.join(", ")
                ))
            }
        }
    }

    // ---- Changes (used by the change log) ----

    /// Adds a thing on top of the base.
    pub fn add_node(
        &mut self,
        key: &str,
        node_type: &str,
        name: Option<&str>,
        attrs: &[(String, String)],
    ) -> Result<NodeId, String> {
        if key.is_empty() {
            return Err("a thing has an empty id".into());
        }
        if self.find_key(key).is_some() {
            return Err(format!("a thing with the id '{key}' already exists"));
        }
        let n = NodeId::try_from(self.node_count()).map_err(|_| "too many things".to_string())?;
        let t = self.types.intern(node_type)?;
        let attrs = self.intern_attrs(attrs)?;
        let d = &mut self.delta;
        d.node_type.push(t);
        d.keys.push(key.to_string());
        d.names
            .push(name.filter(|s| !s.is_empty()).unwrap_or(key).to_string());
        d.key_index.insert(key.to_string(), n);
        if !attrs.is_empty() {
            d.node_attrs.insert(n, attrs);
        }
        d.changes += 1;
        Ok(n)
    }

    /// Adds a connection on top of the base. Both ends must exist.
    pub fn add_edge(
        &mut self,
        from: &str,
        to: &str,
        kind: &str,
        start: i32,
        end: i32,
        attrs: &[(String, String)],
    ) -> Result<EdgeId, String> {
        let f = self
            .find_key(from)
            .ok_or_else(|| format!("no thing has the id '{from}'"))?;
        let t = self
            .find_key(to)
            .ok_or_else(|| format!("no thing has the id '{to}'"))?;
        if start >= end {
            return Err(format!("connection {from} -> {to} ends before it starts"));
        }
        let e =
            EdgeId::try_from(self.edge_count()).map_err(|_| "too many connections".to_string())?;
        let k = self.kinds.intern(kind)?;
        let attrs = self.intern_attrs(attrs)?;
        let d = &mut self.delta;
        d.edge_from.push(f);
        d.edge_to.push(t);
        d.edge_kind.push(k);
        d.edge_start.push(start);
        d.edge_end.push(end);
        if !attrs.is_empty() {
            d.edge_attrs.insert(e, attrs);
        }
        d.extra_out.entry(f).or_default().push(e);
        d.extra_in.entry(t).or_default().push(e);
        d.changes += 1;
        Ok(e)
    }

    /// The connection from `from` to `to` of this kind that has not ended, if there is one.
    pub fn open_edge(&self, from: NodeId, to: NodeId, kind: u16) -> Option<EdgeId> {
        let (base, added) = self.out_edges(from);
        base.iter().chain(added).copied().find(|&e| {
            self.edge_to(e) == to && self.edge_kind(e) == kind && self.edge_end(e) == NEVER_END
        })
    }

    /// Ends the open connection from `from` to `to` of this kind on `day`.
    pub fn end_edge(
        &mut self,
        from: &str,
        to: &str,
        kind: &str,
        day: i32,
    ) -> Result<EdgeId, String> {
        let missing = || format!("there is no open '{kind}' connection from '{from}' to '{to}'");
        let f = self.find_key(from).ok_or_else(missing)?;
        let t = self.find_key(to).ok_or_else(missing)?;
        let k = self.kinds.get(kind).ok_or_else(missing)?;
        let e = self.open_edge(f, t, k).ok_or_else(missing)?;
        if day <= self.edge_start(e) {
            return Err(format!(
                "the '{kind}' connection from '{from}' to '{to}' started on {}, so it cannot end on {}",
                crate::time::format_date(self.edge_start(e)),
                crate::time::format_date(day)
            ));
        }
        let base = self.base_edges();
        let d = &mut self.delta;
        match (e as usize).checked_sub(base) {
            None => {
                d.ended.insert(e, day);
            }
            Some(i) => d.edge_end[i] = day,
        }
        d.changes += 1;
        Ok(e)
    }

    fn intern_attrs(&mut self, attrs: &[(String, String)]) -> Result<Vec<(u16, String)>, String> {
        attrs
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(a, v)| Ok((self.attrs.intern(a)?, v.clone())))
            .collect()
    }

    /// A new graph with the overlay folded into the base, ready to be written as a `.ambit` file.
    pub fn compacted(&self) -> Graph {
        let mut b = GraphBuilder::default();
        let attr_names: Vec<u16> = self
            .attrs
            .names()
            .iter()
            .map(|a| b.attrs.intern(a).expect("same labels fit"))
            .collect();
        let remap = |list: Vec<(u16, &str)>| -> Vec<(u16, String)> {
            list.into_iter()
                .map(|(a, v)| (attr_names[a as usize], v.to_string()))
                .collect()
        };
        for n in 0..self.node_count() as NodeId {
            let name = self.name(n);
            let key = self.key(n);
            b.add_node(
                key,
                self.type_name(n),
                (name != key).then_some(name),
                remap(self.node_attrs_of(n)),
            )
            .expect("ids are unique");
        }
        for e in 0..self.edge_count() as EdgeId {
            b.add_edge_ids(
                self.edge_from(e),
                self.edge_to(e),
                self.kind_name(e),
                self.edge_start(e),
                self.edge_end(e),
                remap(self.edge_attrs_of(e)),
            )
            .expect("edges are valid");
        }
        b.skipped_edges = self.skipped_edges;
        b.build()
    }
}

fn lookup(list: Option<&Vec<(u16, String)>>, attr: u16) -> Option<&str> {
    list?
        .iter()
        .find(|(a, _)| *a == attr)
        .map(|(_, v)| v.as_str())
}

/// A fresh, practically unique number for a newly written base.
fn new_base_id() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let mut z = nanos ^ ((std::process::id() as u64) << 32) ^ 0x9e37_79b9_7f4a_7c15;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Collects things and connections, then packs them into a [`Graph`].
#[derive(Default)]
pub struct GraphBuilder {
    node_type: Vec<u16>,
    keys: Vec<u8>,
    key_spans: Vec<u64>,
    names: Vec<Option<String>>,
    node_attrs: Vec<(u32, u16, String)>,
    edge_from: Vec<NodeId>,
    edge_to: Vec<NodeId>,
    edge_kind: Vec<u16>,
    edge_start: Vec<i32>,
    edge_end: Vec<i32>,
    edge_attrs: Vec<(u32, u16, String)>,
    types: Interner,
    kinds: Interner,
    pub attrs: Interner,
    key_index: HashMap<String, NodeId>,
    pub(crate) skipped_edges: u64,
}

impl GraphBuilder {
    pub fn add_node(
        &mut self,
        key: &str,
        node_type: &str,
        name: Option<&str>,
        attrs: Vec<(u16, String)>,
    ) -> Result<NodeId, String> {
        if key.is_empty() {
            return Err("a thing has an empty id".into());
        }
        if self.key_index.contains_key(key) {
            return Err(format!("the id '{key}' appears twice"));
        }
        let n =
            NodeId::try_from(self.node_type.len()).map_err(|_| "too many things".to_string())?;
        let t = self.types.intern(node_type)?;
        self.node_type.push(t);
        self.key_spans.push(self.keys.len() as u64);
        self.keys.extend_from_slice(key.as_bytes());
        self.key_spans.push(self.keys.len() as u64);
        self.names.push(
            name.filter(|s| !s.is_empty() && *s != key)
                .map(str::to_string),
        );
        self.node_attrs
            .extend(attrs.into_iter().map(|(a, v)| (n, a, v)));
        self.key_index.insert(key.to_string(), n);
        Ok(n)
    }

    /// Adds a connection. Returns `Ok(false)` and skips it when either end is not a known thing.
    pub fn add_edge(
        &mut self,
        from: &str,
        to: &str,
        kind: &str,
        start: i32,
        end: i32,
        attrs: Vec<(u16, String)>,
    ) -> Result<bool, String> {
        let (Some(&f), Some(&t)) = (self.key_index.get(from), self.key_index.get(to)) else {
            self.skipped_edges += 1;
            return Ok(false);
        };
        if start >= end {
            return Err(format!("connection {from} -> {to} ends before it starts"));
        }
        let e = EdgeId::try_from(self.edge_from.len())
            .map_err(|_| "too many connections".to_string())?;
        let k = self.kinds.intern(kind)?;
        self.edge_from.push(f);
        self.edge_to.push(t);
        self.edge_kind.push(k);
        self.edge_start.push(start);
        self.edge_end.push(end);
        self.edge_attrs
            .extend(attrs.into_iter().map(|(a, v)| (e, a, v)));
        Ok(true)
    }

    /// Adds a connection between things already added, by their numbers.
    pub fn add_edge_ids(
        &mut self,
        f: NodeId,
        t: NodeId,
        kind: &str,
        start: i32,
        end: i32,
        attrs: Vec<(u16, String)>,
    ) -> Result<(), String> {
        let n = self.node_type.len() as NodeId;
        if f >= n || t >= n {
            return Err("connection end is not a known thing".into());
        }
        let e = self.edge_from.len() as EdgeId;
        let k = self.kinds.intern(kind)?;
        self.edge_from.push(f);
        self.edge_to.push(t);
        self.edge_kind.push(k);
        self.edge_start.push(start);
        self.edge_end.push(end);
        self.edge_attrs
            .extend(attrs.into_iter().map(|(a, v)| (e, a, v)));
        Ok(())
    }

    pub fn build(self) -> Graph {
        let n = self.node_type.len();

        // Ids first, then names. A name equal to the id points at the id's bytes.
        let mut bytes = self.keys;
        let mut spans = self.key_spans;
        spans.reserve(2 * n);
        for (i, name) in self.names.iter().enumerate() {
            match name {
                None => {
                    let (s, e) = (spans[2 * i], spans[2 * i + 1]);
                    spans.push(s);
                    spans.push(e);
                }
                Some(name) => {
                    spans.push(bytes.len() as u64);
                    bytes.extend_from_slice(name.as_bytes());
                    spans.push(bytes.len() as u64);
                }
            }
        }
        let text = Strings {
            spans: spans.into(),
            bytes: bytes.into(),
        };

        let mut key_order: Vec<u32> = (0..n as u32).collect();
        key_order.sort_unstable_by(|&a, &b| text.get(a as usize).cmp(text.get(b as usize)));

        let out = Csr::build(n, &self.edge_from);
        let inc = Csr::build(n, &self.edge_to);
        Graph {
            node_type: self.node_type.into(),
            text,
            key_order: key_order.into(),
            node_attrs: pack_attrs(self.node_attrs),
            edge_from: self.edge_from.into(),
            edge_to: self.edge_to.into(),
            edge_kind: self.edge_kind.into(),
            edge_start: self.edge_start.into(),
            edge_end: self.edge_end.into(),
            edge_attrs: pack_attrs(self.edge_attrs),
            out,
            inc,
            types: self.types,
            kinds: self.kinds,
            attrs: self.attrs,
            skipped_edges: self.skipped_edges,
            base_id: new_base_id(),
            delta: Delta::default(),
        }
    }
}

fn pack_attrs(mut rows: Vec<(u32, u16, String)>) -> Attrs {
    rows.sort_by_key(|r| r.0);
    let mut owner = Vec::with_capacity(rows.len());
    let mut attr = Vec::with_capacity(rows.len());
    let mut spans = Vec::with_capacity(rows.len() * 2);
    let mut bytes = Vec::new();
    for (o, a, v) in rows {
        owner.push(o);
        attr.push(a);
        spans.push(bytes.len() as u64);
        bytes.extend_from_slice(v.as_bytes());
        spans.push(bytes.len() as u64);
    }
    Attrs {
        owner: owner.into(),
        attr: attr.into(),
        values: Strings {
            spans: spans.into(),
            bytes: bytes.into(),
        },
    }
}

/// Opens a data source: a `.ambit` file (with its change log replayed on top), or a folder with
/// `nodes.csv` and `edges.csv`.
pub fn open(path: &Path) -> Result<Graph, String> {
    if path.is_dir() {
        return load_dir(path);
    }
    let mut g = crate::format::open(path)?;
    let replay = crate::log::read(path, g.base_id)?;
    for (i, c) in replay.changes.iter().enumerate() {
        c.apply(&mut g).map_err(|e| {
            format!(
                "{}: change {} in the change log cannot be applied: {e}",
                path.display(),
                i + 1
            )
        })?;
    }
    g.delta.warning = replay.warning;
    Ok(g)
}

/// Loads `nodes.csv` and `edges.csv` from a folder.
///
/// - `nodes.csv` needs `id` and `type`; `name` is optional. Every other column is an attribute.
/// - `edges.csv` needs `from`, `to` and `kind`; `start` and `end` (YYYY-MM-DD) are optional.
///   Every other column is an attribute. An empty `start` means "always"; an empty `end`
///   means "still true". `end` is the first day the connection no longer exists.
pub fn load_dir(dir: &Path) -> Result<Graph, String> {
    let mut b = GraphBuilder::default();

    let path = dir.join("nodes.csv");
    let mut rdr = csv_reader(&path)?;
    let headers = rdr
        .headers()
        .map_err(|e| format!("{}: {e}", path.display()))?
        .clone();
    let id_c = column(&headers, "id", &path)?;
    let type_c = column(&headers, "type", &path)?;
    let name_c = headers.iter().position(|h| h == "name");
    let extra = attr_columns(&mut b, &headers, &[Some(id_c), Some(type_c), name_c])?;
    let mut rec = csv::StringRecord::new();
    while rdr
        .read_record(&mut rec)
        .map_err(|e| format!("{}: {e}", path.display()))?
    {
        let attrs = row_attrs(&rec, &extra);
        b.add_node(&rec[id_c], &rec[type_c], name_c.map(|c| &rec[c]), attrs)
            .map_err(|e| format!("{} line {}: {e}", path.display(), line(&rec)))?;
    }

    let path = dir.join("edges.csv");
    let mut rdr = csv_reader(&path)?;
    let headers = rdr
        .headers()
        .map_err(|e| format!("{}: {e}", path.display()))?
        .clone();
    let from_c = column(&headers, "from", &path)?;
    let to_c = column(&headers, "to", &path)?;
    let kind_c = column(&headers, "kind", &path)?;
    let start_c = headers.iter().position(|h| h == "start");
    let end_c = headers.iter().position(|h| h == "end");
    let extra = attr_columns(
        &mut b,
        &headers,
        &[Some(from_c), Some(to_c), Some(kind_c), start_c, end_c],
    )?;
    while rdr
        .read_record(&mut rec)
        .map_err(|e| format!("{}: {e}", path.display()))?
    {
        let at = |e: String| format!("{} line {}: {e}", path.display(), line(&rec));
        let start = optional_date(start_c.map(|c| &rec[c]), NEVER_START).map_err(at)?;
        let end = optional_date(end_c.map(|c| &rec[c]), NEVER_END).map_err(at)?;
        let attrs = row_attrs(&rec, &extra);
        b.add_edge(&rec[from_c], &rec[to_c], &rec[kind_c], start, end, attrs)
            .map_err(at)?;
    }

    Ok(b.build())
}

fn csv_reader(path: &Path) -> Result<csv::Reader<std::fs::File>, String> {
    csv::ReaderBuilder::new()
        .buffer_capacity(1 << 20)
        .from_path(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))
}

fn column(headers: &csv::StringRecord, name: &str, path: &Path) -> Result<usize, String> {
    headers
        .iter()
        .position(|h| h == name)
        .ok_or_else(|| format!("{} needs a '{name}' column", path.display()))
}

fn attr_columns(
    b: &mut GraphBuilder,
    headers: &csv::StringRecord,
    taken: &[Option<usize>],
) -> Result<Vec<(usize, u16)>, String> {
    let mut out = Vec::new();
    for (i, h) in headers.iter().enumerate() {
        if !taken.contains(&Some(i)) {
            out.push((i, b.attrs.intern(h)?));
        }
    }
    Ok(out)
}

fn row_attrs(rec: &csv::StringRecord, extra: &[(usize, u16)]) -> Vec<(u16, String)> {
    extra
        .iter()
        .filter_map(|&(i, a)| {
            rec.get(i)
                .filter(|v| !v.is_empty())
                .map(|v| (a, v.to_string()))
        })
        .collect()
}

fn optional_date(value: Option<&str>, default: i32) -> Result<i32, String> {
    match value.map(str::trim) {
        None | Some("") => Ok(default),
        Some(s) => parse_date(s),
    }
}

fn line(rec: &csv::StringRecord) -> u64 {
    rec.position().map_or(0, |p| p.line())
}
