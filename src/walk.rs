//! Following chains of connections from a starting point.
//!
//! The walk is breadth-first over pairs of (thing, position in the rule), so a thing can be
//! visited once per rule position. That is what lets a rule say "group, then role" and still
//! stop at loops in the data.

use std::collections::VecDeque;

use crate::hash::{FxHashMap, FxHashSet};

use crate::graph::{EdgeId, Graph, NodeId};
use crate::rules::{Dir, Rule};
use crate::time::NEVER_END;

/// Is the connection alive on day `at`? With no day given, "alive" means "has not ended".
#[inline]
pub fn alive(g: &Graph, e: EdgeId, at: Option<i32>) -> bool {
    match at {
        None => g.edge_end(e) == NEVER_END,
        Some(t) => g.edge_start(e) <= t && t < g.edge_end(e),
    }
}

/// One connection followed on the way to a result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hop {
    pub edge: EdgeId,
    pub dir: Dir,
}

impl Hop {
    /// The thing this hop arrives at.
    pub fn arrives_at(&self, g: &Graph) -> NodeId {
        match self.dir {
            Dir::Out => g.edge_to(self.edge),
            Dir::In => g.edge_from(self.edge),
        }
    }
}

/// A thing the walk reached, and one example path to it when paths were asked for.
#[derive(Debug)]
pub struct Found {
    pub node: NodeId,
    pub path: Option<Vec<Hop>>,
    /// Connections on the shortest path from the start: the walk is breadth-first, so the first
    /// time a thing is reached is by a shortest path.
    pub hops: u32,
}

type Key = u64;

/// Where a visit came from: the previous (thing, rule position), and the connection followed
/// (`None` when the rule moved on without following a connection).
type Parent = (Key, Option<Hop>);

fn key(n: NodeId, state: u16) -> Key {
    ((n as u64) << 16) | state as u64
}

/// Reusable walk buffers, so walking from millions of starting points does not allocate each time.
#[derive(Default)]
pub struct Walker {
    visited: FxHashSet<Key>,
    parents: FxHashMap<Key, Parent>,
    accepted: FxHashSet<NodeId>,
    /// (thing, rule position, connections followed so far)
    queue: VecDeque<(NodeId, u16, u32)>,
    stack: Vec<(NodeId, u16, Option<Parent>, u32)>,
    /// A thing forward walks never enter, as if it were removed (see `block`).
    blocked: Option<NodeId>,
    /// A connection forward walks never follow, as if it were removed (see `block_edge`).
    blocked_edge: Option<EdgeId>,
}

impl Walker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes later forward walks (`run`) act as if thing `n` were removed: they never enter it,
    /// so they neither reach it nor pass through it. `None` lifts the block.
    pub fn block(&mut self, n: Option<NodeId>) {
        self.blocked = n;
    }

    /// Makes later forward walks act as if connection `e` were removed. `None` lifts the block.
    pub fn block_edge(&mut self, e: Option<EdgeId>) {
        self.blocked_edge = e;
    }

    /// Everything `src` reaches under `rule` on day `at`, in the order found (nearest first).
    /// The start itself is never part of the result.
    pub fn run(
        &mut self,
        g: &Graph,
        rule: &Rule,
        src: NodeId,
        at: Option<i32>,
        with_paths: bool,
    ) -> Vec<Found> {
        self.visited.clear();
        self.parents.clear();
        self.accepted.clear();
        self.queue.clear();
        let mut found = Vec::new();
        if !rule.start.ok(g, src) {
            return found;
        }

        self.visit(rule, src, src, 0, None, with_paths, 0, &mut found);
        while let Some((n, s, depth)) = self.queue.pop_front() {
            for &(step_index, next) in &rule.states[s as usize].trans {
                let step = &rule.steps[step_index as usize];
                let edges = match step.dir {
                    Dir::Out => g.out_edges(n),
                    Dir::In => g.in_edges(n),
                };
                for &e in edges.0.iter().chain(edges.1) {
                    if !alive(g, e, at) || !step.edge_ok(g, e) || self.blocked_edge == Some(e) {
                        continue;
                    }
                    let hop = Hop {
                        edge: e,
                        dir: step.dir,
                    };
                    let m = hop.arrives_at(g);
                    if !step.to.ok(g, m) || self.blocked == Some(m) {
                        continue;
                    }
                    self.visit(
                        rule,
                        src,
                        m,
                        next,
                        Some((key(n, s), Some(hop))),
                        with_paths,
                        depth + 1,
                        &mut found,
                    );
                }
            }
        }

        if with_paths {
            for f in &mut found {
                f.path = Some(self.path_to(key(f.node, rule.accept)));
            }
        }
        found
    }

    #[allow(clippy::too_many_arguments)]
    fn visit(
        &mut self,
        rule: &Rule,
        src: NodeId,
        n: NodeId,
        s: u16,
        parent: Option<Parent>,
        with_paths: bool,
        depth: u32,
        found: &mut Vec<Found>,
    ) {
        self.stack.push((n, s, parent, depth));
        while let Some((n, s, parent, depth)) = self.stack.pop() {
            let k = key(n, s);
            if !self.visited.insert(k) {
                continue;
            }
            if with_paths {
                if let Some(p) = parent {
                    self.parents.insert(k, p);
                }
            }
            if s == rule.accept && n != src && self.accepted.insert(n) {
                found.push(Found {
                    node: n,
                    path: None,
                    hops: depth,
                });
            }
            self.queue.push_back((n, s, depth));
            for &t in &rule.states[s as usize].eps {
                self.stack.push((n, t, Some((k, None)), depth));
            }
        }
    }

    /// Every start that reaches `dst` under `rule` on day `at`, found by walking backward from
    /// `dst` once instead of forward from every start. The result equals
    /// `{ s : run(g, rule, s, at) contains dst }`, in the order found.
    pub fn run_reverse(
        &mut self,
        g: &Graph,
        rule: &Rule,
        dst: NodeId,
        at: Option<i32>,
    ) -> Vec<NodeId> {
        self.visited.clear();
        self.accepted.clear();
        self.queue.clear();
        let mut found = Vec::new();

        self.visit_reverse(g, rule, dst, dst, rule.accept, &mut found);
        while let Some((n, s, _)) = self.queue.pop_front() {
            for &(step_index, prev) in &rule.rev[s as usize].trans {
                let step = &rule.steps[step_index as usize];
                // Going forward, this step arrived at `n`, so `n` must pass the step's filter.
                if !step.to.ok(g, n) {
                    continue;
                }
                // Going forward along `out`, `n` was the edge's `to` end, so look at edges
                // arriving at `n`; along `in`, the other way round.
                let edges = match step.dir {
                    Dir::Out => g.in_edges(n),
                    Dir::In => g.out_edges(n),
                };
                for &e in edges.0.iter().chain(edges.1) {
                    if !alive(g, e, at) || !step.edge_ok(g, e) {
                        continue;
                    }
                    let m = match step.dir {
                        Dir::Out => g.edge_from(e),
                        Dir::In => g.edge_to(e),
                    };
                    self.visit_reverse(g, rule, dst, m, prev, &mut found);
                }
            }
        }
        found
    }

    fn visit_reverse(
        &mut self,
        g: &Graph,
        rule: &Rule,
        dst: NodeId,
        n: NodeId,
        s: u16,
        found: &mut Vec<NodeId>,
    ) {
        self.stack.push((n, s, None, 0));
        while let Some((n, s, _, _)) = self.stack.pop() {
            if !self.visited.insert(key(n, s)) {
                continue;
            }
            if s == 0 && n != dst && rule.start.ok(g, n) && self.accepted.insert(n) {
                found.push(n);
            }
            self.queue.push_back((n, s, 0));
            for &t in &rule.rev[s as usize].eps {
                self.stack.push((n, t, None, 0));
            }
        }
    }

    fn path_to(&self, mut k: Key) -> Vec<Hop> {
        let mut hops = Vec::new();
        while let Some(&(prev, hop)) = self.parents.get(&k) {
            if let Some(h) = hop {
                hops.push(h);
            }
            k = prev;
        }
        hops.reverse();
        hops
    }
}

/// Writes a path as `A -[kind]-> B <-[kind]- C`.
pub fn render_path(g: &Graph, src: NodeId, hops: &[Hop]) -> String {
    let mut s = g.name(src).to_string();
    for h in hops {
        let kind = g.kind_name(h.edge);
        let arrow = match h.dir {
            Dir::Out => format!(" -[{kind}]-> "),
            Dir::In => format!(" <-[{kind}]- "),
        };
        s.push_str(&arrow);
        s.push_str(g.name(h.arrives_at(g)));
    }
    s
}
