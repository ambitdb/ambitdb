//! Walking from every allowed starting point, spread over threads.
//!
//! Walks from different starting points never touch each other, so each thread takes the next
//! chunk of starting points, walks them with its own buffers, and hands the result back. Results
//! are passed on in chunk order, so the output is the same whatever the thread count.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use crate::graph::{EdgeId, Graph, NodeId};
use crate::hash::FxHashMap;
use crate::rules::Rule;
use crate::walk::Walker;

/// Starting points per chunk. Small enough to balance threads, large enough to be cheap.
const CHUNK: usize = 512;

/// Every node at least one rule may start from, in id order.
pub fn starting_points(g: &Graph, rules: &[Rule]) -> Vec<NodeId> {
    (0..g.node_count() as NodeId)
        .filter(|&n| rules.iter().any(|r| r.start.ok(g, n)))
        .collect()
}

/// For one start: each reached end, with the indexes of the rules that reached it, in the order
/// first found.
pub struct Ends {
    walker: Walker,
    per_end: FxHashMap<NodeId, Vec<u16>>,
    /// Fewest connections from the start to each end, over all rules.
    hops: FxHashMap<NodeId, u32>,
    order: Vec<NodeId>,
}

impl Default for Ends {
    fn default() -> Self {
        Ends {
            walker: Walker::new(),
            per_end: FxHashMap::default(),
            hops: FxHashMap::default(),
            order: Vec::new(),
        }
    }
}

impl Ends {
    /// Walks every rule from `src` and returns the ends with their rule indexes.
    pub fn compute(
        &mut self,
        g: &Graph,
        rules: &[Rule],
        src: NodeId,
        at: Option<i32>,
    ) -> impl Iterator<Item = (NodeId, &[u16])> {
        self.per_end.clear();
        self.hops.clear();
        self.order.clear();
        for (ri, rule) in rules.iter().enumerate() {
            for f in self.walker.run(g, rule, src, at, false) {
                let h = self.hops.entry(f.node).or_insert(f.hops);
                *h = (*h).min(f.hops);
                let order = &mut self.order;
                self.per_end
                    .entry(f.node)
                    .or_insert_with(|| {
                        order.push(f.node);
                        Vec::new()
                    })
                    .push(ri as u16);
            }
        }
        self.order.iter().map(|n| (*n, self.per_end[n].as_slice()))
    }

    /// The walker, for walks that need more than `compute` gives (such as paths).
    pub fn walker(&mut self) -> &mut Walker {
        &mut self.walker
    }

    /// Makes later `compute` calls act as if thing `n` were removed (see `Walker::block`).
    pub fn block(&mut self, n: Option<NodeId>) {
        self.walker.block(n);
    }

    /// Makes later `compute` calls act as if connection `e` were removed.
    pub fn block_edge(&mut self, e: Option<EdgeId>) {
        self.walker.block_edge(e);
    }

    /// The fewest connections to `end` found by the last `compute`.
    pub fn hops(&self, end: NodeId) -> u32 {
        self.hops.get(&end).copied().unwrap_or(0)
    }
}

/// Runs `work` on chunks of `starts` across `threads` threads, and calls `consume` with each
/// chunk's result in chunk order.
pub fn par_chunks<T, W, C>(starts: &[NodeId], threads: usize, work: W, mut consume: C)
where
    T: Send,
    W: Fn(&mut Ends, &[NodeId]) -> T + Sync,
    C: FnMut(T),
{
    let chunks = starts.len().div_ceil(CHUNK);
    let next = AtomicUsize::new(0);
    let threads = threads.max(1).min(chunks.max(1));
    // A bounded channel stops fast workers from running far ahead of the writer.
    let (tx, rx) = mpsc::sync_channel::<(usize, T)>(threads * 4);

    std::thread::scope(|scope| {
        for _ in 0..threads {
            let tx = tx.clone();
            let (next, work) = (&next, &work);
            scope.spawn(move || {
                let mut ends = Ends::default();
                loop {
                    let c = next.fetch_add(1, Ordering::Relaxed);
                    if c >= chunks {
                        break;
                    }
                    let slice = &starts[c * CHUNK..((c + 1) * CHUNK).min(starts.len())];
                    if tx.send((c, work(&mut ends, slice))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);

        let mut waiting: BTreeMap<usize, T> = BTreeMap::new();
        let mut expected = 0;
        for (c, result) in rx {
            waiting.insert(c, result);
            while let Some(r) = waiting.remove(&expected) {
                consume(r);
                expected += 1;
            }
        }
    });
}

/// The number of threads to use when the user does not say.
pub fn default_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}
