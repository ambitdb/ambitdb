//! What changed between two days, and which connections caused it.
//!
//! - [`diff_from`]: what one thing gained or lost access to.
//! - [`diff_to`]: which things gained or lost a path to one target. This walks backward from the
//!   target once per day (see [`Walker::run_reverse`]) instead of forward from every start.
//!
//! Every change comes with one example path and its causes: the connections on that path that
//! were not alive on the other day. A gained path has at least one connection that started in
//! between; a lost path has at least one that ended. There may be other paths too; the example
//! is the shortest one the walk found.

use crate::graph::{EdgeId, Graph, NodeId};
use crate::hash::{FxHashMap, FxHashSet};
use crate::rules::Rule;
use crate::walk::{alive, Hop, Walker};

/// One thing that gained or lost access.
#[derive(Debug)]
pub struct Change {
    /// The thing reached (for `diff_from`) or the start that reaches the target (for `diff_to`).
    pub node: NodeId,
    /// The rule that found the example path.
    pub rule: usize,
    /// The example path, from the start to the end, on the day the access existed.
    pub path: Vec<Hop>,
    /// Connections on `path` that did not exist on the other day.
    pub causes: Vec<EdgeId>,
}

#[derive(Debug, Default)]
pub struct Diff {
    pub gained: Vec<Change>,
    pub lost: Vec<Change>,
    /// Totals, which can be larger than the lists when a limit was applied.
    pub gained_total: usize,
    pub lost_total: usize,
}

/// What `src` reaches on `after` but not on `before` (gained), and the other way round (lost).
pub fn diff_from(
    g: &Graph,
    rules: &[Rule],
    src: NodeId,
    before: Option<i32>,
    after: Option<i32>,
) -> Diff {
    let mut walker = Walker::new();
    let then = reached(&mut walker, g, rules, src, before);
    let now = reached(&mut walker, g, rules, src, after);
    let explain = |list: &[(NodeId, usize, Vec<Hop>)],
                   other: &FxHashMap<NodeId, usize>,
                   other_day: Option<i32>|
     -> Vec<Change> {
        list.iter()
            .filter(|(n, _, _)| !other.contains_key(n))
            .map(|(n, rule, path)| Change {
                node: *n,
                rule: *rule,
                causes: causes(g, path, other_day),
                path: path.clone(),
            })
            .collect()
    };
    let gained = explain(&now.0, &then.1, before);
    let lost = explain(&then.0, &now.1, after);
    Diff {
        gained_total: gained.len(),
        lost_total: lost.len(),
        gained,
        lost,
    }
}

/// Which starts gained or lost a path to `dst` between `before` and `after`. At most `limit`
/// changes of each kind are explained with a path; the totals count all of them.
pub fn diff_to(
    g: &Graph,
    rules: &[Rule],
    dst: NodeId,
    before: Option<i32>,
    after: Option<i32>,
    limit: usize,
) -> Diff {
    let mut walker = Walker::new();
    let then = starts_reaching(&mut walker, g, rules, dst, before);
    let now = starts_reaching(&mut walker, g, rules, dst, after);

    let mut gained: Vec<NodeId> = now.iter().copied().filter(|n| !then.contains(n)).collect();
    let mut lost: Vec<NodeId> = then.iter().copied().filter(|n| !now.contains(n)).collect();
    gained.sort_unstable_by(|&a, &b| g.key(a).cmp(g.key(b)));
    lost.sort_unstable_by(|&a, &b| g.key(a).cmp(g.key(b)));

    let explain = |walker: &mut Walker,
                   starts: &[NodeId],
                   day: Option<i32>,
                   other_day: Option<i32>|
     -> Vec<Change> {
        starts
            .iter()
            .take(limit)
            .filter_map(|&s| {
                let (rule, path) = path_between(walker, g, rules, s, dst, day)?;
                Some(Change {
                    node: s,
                    rule,
                    causes: causes(g, &path, other_day),
                    path,
                })
            })
            .collect()
    };
    Diff {
        gained_total: gained.len(),
        lost_total: lost.len(),
        gained: explain(&mut walker, &gained, after, before),
        lost: explain(&mut walker, &lost, before, after),
    }
}

/// Everything `src` reaches on `day` under any rule, with the first rule and path that reached
/// it: as a list in the order found, and as a lookup.
#[allow(clippy::type_complexity)]
fn reached(
    walker: &mut Walker,
    g: &Graph,
    rules: &[Rule],
    src: NodeId,
    day: Option<i32>,
) -> (Vec<(NodeId, usize, Vec<Hop>)>, FxHashMap<NodeId, usize>) {
    let mut list = Vec::new();
    let mut index = FxHashMap::default();
    for (ri, rule) in rules.iter().enumerate() {
        for f in walker.run(g, rule, src, day, true) {
            if let std::collections::hash_map::Entry::Vacant(v) = index.entry(f.node) {
                v.insert(list.len());
                list.push((f.node, ri, f.path.unwrap_or_default()));
            }
        }
    }
    (list, index)
}

/// Every start that reaches `dst` on `day` under any rule.
fn starts_reaching(
    walker: &mut Walker,
    g: &Graph,
    rules: &[Rule],
    dst: NodeId,
    day: Option<i32>,
) -> FxHashSet<NodeId> {
    let mut set = FxHashSet::default();
    for rule in rules {
        set.extend(walker.run_reverse(g, rule, dst, day));
    }
    set
}

/// The first rule that takes `src` to `dst` on `day`, and its path.
fn path_between(
    walker: &mut Walker,
    g: &Graph,
    rules: &[Rule],
    src: NodeId,
    dst: NodeId,
    day: Option<i32>,
) -> Option<(usize, Vec<Hop>)> {
    rules.iter().enumerate().find_map(|(ri, rule)| {
        walker
            .run(g, rule, src, day, true)
            .into_iter()
            .find(|f| f.node == dst)
            .map(|f| (ri, f.path.unwrap_or_default()))
    })
}

/// The connections on `path` that were not alive on `other_day`.
fn causes(g: &Graph, path: &[Hop], other_day: Option<i32>) -> Vec<EdgeId> {
    path.iter()
        .map(|h| h.edge)
        .filter(|&e| !alive(g, e, other_day))
        .collect()
}
