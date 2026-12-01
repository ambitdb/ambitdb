//! Rules say which chains of connections count as access.
//!
//! A rule is a starting filter plus a list of steps. Each step follows one connection, forward
//! (`dir = "out"`) or backward (`dir = "in"`), and can require a kind of connection, a type of
//! thing at the far end, and attribute values. A step can repeat, for example "zero or more
//! group memberships". Rules live in a TOML file:
//!
//! ```toml
//! [[rule]]
//! name = "through-a-role"
//! start = { type = ["key", "person"] }
//!
//!   [[rule.step]]
//!   kind = "member of"
//!   to = "group"
//!   repeat = { min = 0 }      # zero or more, no upper limit
//!
//!   [[rule.step]]
//!   to = "role"
//! ```
//!
//! Inside, each rule becomes a small state machine (a regular-path automaton): the walk tracks
//! both where it is in the graph and how far it is through the rule.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::graph::{EdgeId, Graph, NodeId};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleFile {
    #[serde(rename = "rule", default)]
    rules: Vec<RuleSpec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleSpec {
    name: String,
    #[serde(default)]
    start: NodeFilterSpec,
    #[serde(rename = "step", default)]
    steps: Vec<StepSpec>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct NodeFilterSpec {
    #[serde(rename = "type")]
    node_type: Option<OneOrMany>,
    #[serde(rename = "where", default)]
    attrs: BTreeMap<String, CondSpec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StepSpec {
    kind: Option<OneOrMany>,
    #[serde(default)]
    dir: Dir,
    to: Option<OneOrMany>,
    #[serde(rename = "where", default)]
    edge_where: BTreeMap<String, CondSpec>,
    #[serde(default)]
    to_where: BTreeMap<String, CondSpec>,
    repeat: Option<RepeatSpec>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn list(&self) -> Vec<&str> {
        match self {
            OneOrMany::One(s) => vec![s.as_str()],
            OneOrMany::Many(v) => v.iter().map(String::as_str).collect(),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CondSpec {
    Equals(String),
    Op(OpSpec),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpSpec {
    equals: Option<String>,
    not: Option<String>,
    contains: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepeatSpec {
    #[serde(default = "one")]
    min: u32,
    max: Option<u32>,
}

fn one() -> u32 {
    1
}

/// Which way a step follows a connection.
#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Dir {
    /// From the connection's `from` side to its `to` side.
    #[default]
    Out,
    /// Against the arrow: from `to` back to `from`.
    In,
}

/// A test on one attribute. A missing attribute never equals anything, so `not` passes on it,
/// the same way SQL's `IS NOT TRUE` passes on NULL.
#[derive(Clone)]
pub struct Cond {
    attr: Option<u16>,
    op: Op,
}

#[derive(Clone)]
enum Op {
    Equals(String),
    Not(String),
    /// The value is a list separated by `,` or `|`, and one item equals this.
    Contains(String),
}

impl Cond {
    fn ok(&self, value: Option<&str>) -> bool {
        let value = if self.attr.is_some() { value } else { None };
        match &self.op {
            Op::Equals(v) => value == Some(v.as_str()),
            Op::Not(v) => value != Some(v.as_str()),
            Op::Contains(v) => value.is_some_and(|x| x.split([',', '|']).any(|p| p.trim() == v)),
        }
    }
}

/// Which things a rule may start from, or a step may arrive at.
#[derive(Default, Clone)]
pub struct NodeFilter {
    types: Option<Vec<bool>>,
    conds: Vec<Cond>,
}

impl NodeFilter {
    pub fn ok(&self, g: &Graph, n: NodeId) -> bool {
        if let Some(types) = &self.types {
            if !types[g.node_type(n) as usize] {
                return false;
            }
        }
        self.conds
            .iter()
            .all(|c| c.ok(c.attr.and_then(|a| g.node_attr(n, a))))
    }
}

#[derive(Clone)]
pub struct Step {
    kinds: Option<Vec<bool>>,
    pub dir: Dir,
    pub to: NodeFilter,
    edge_conds: Vec<Cond>,
}

impl Step {
    pub fn edge_ok(&self, g: &Graph, e: EdgeId) -> bool {
        if let Some(kinds) = &self.kinds {
            if !kinds[g.edge_kind(e) as usize] {
                return false;
            }
        }
        self.edge_conds
            .iter()
            .all(|c| c.ok(c.attr.and_then(|a| g.edge_attr(e, a))))
    }
}

/// One position inside a rule. `trans` holds (step index, next state) pairs; `eps` holds states
/// reachable without following a connection (used to skip optional steps).
#[derive(Default, Clone)]
pub struct State {
    pub trans: Vec<(u16, u16)>,
    pub eps: Vec<u16>,
}

#[derive(Clone)]
pub struct Rule {
    pub name: String,
    pub start: NodeFilter,
    pub steps: Vec<Step>,
    pub states: Vec<State>,
    /// The same state machine with every arrow turned around, for walking backward from an end
    /// to the starts that reach it. `rev[t].trans` holds (step index, previous state) pairs.
    pub rev: Vec<State>,
    pub accept: u16,
}

/// Highest `repeat.max` allowed; each allowed repetition becomes its own state.
const MAX_UNROLL: u32 = 1000;

/// Reads a rule file and prepares its rules for one graph.
pub fn load_rules(path: &Path, g: &Graph) -> Result<Vec<Rule>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    parse_rules(&text, g).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn parse_rules(text: &str, g: &Graph) -> Result<Vec<Rule>, String> {
    let file: RuleFile = toml::from_str(text).map_err(|e| e.to_string())?;
    if file.rules.is_empty() {
        return Err("the file has no [[rule]] entries".into());
    }
    let mut seen = std::collections::HashSet::new();
    let mut rules = Vec::new();
    for spec in &file.rules {
        if !seen.insert(spec.name.as_str()) {
            return Err(format!("two rules are named '{}'", spec.name));
        }
        rules.push(compile(spec, g).map_err(|e| format!("rule '{}': {e}", spec.name))?);
    }
    Ok(rules)
}

/// The rule used when no rule file is given: follow any connection forward, any number of times.
pub fn any_path(g: &Graph) -> Rule {
    let spec = RuleSpec {
        name: "any".into(),
        start: NodeFilterSpec::default(),
        steps: vec![StepSpec {
            kind: None,
            dir: Dir::Out,
            to: None,
            edge_where: BTreeMap::new(),
            to_where: BTreeMap::new(),
            repeat: Some(RepeatSpec { min: 1, max: None }),
        }],
    };
    compile(&spec, g).expect("the built-in rule is valid")
}

fn compile(spec: &RuleSpec, g: &Graph) -> Result<Rule, String> {
    if spec.steps.is_empty() {
        return Err("it needs at least one [[rule.step]]".into());
    }
    let start = node_filter(&spec.start.node_type, &spec.start.attrs, g)?;
    let mut steps = Vec::new();
    for s in &spec.steps {
        let kinds = s
            .kind
            .as_ref()
            .map(|k| mask(&k.list(), g.kinds.len(), |x| g.kinds.get(x)));
        steps.push(Step {
            kinds,
            dir: s.dir,
            to: node_filter(&s.to, &s.to_where, g)?,
            edge_conds: conds(&s.edge_where, g)?,
        });
    }

    let mut states: Vec<State> = vec![State::default()];
    let mut cur: usize = 0;
    let new_state = |states: &mut Vec<State>| -> Result<usize, String> {
        if states.len() >= u16::MAX as usize {
            return Err("the rule is too large".into());
        }
        states.push(State::default());
        Ok(states.len() - 1)
    };
    for (i, s) in spec.steps.iter().enumerate() {
        let step = i as u16;
        match &s.repeat {
            None => {
                let next = new_state(&mut states)?;
                states[cur].trans.push((step, next as u16));
                cur = next;
            }
            Some(RepeatSpec {
                min,
                max: Some(max),
            }) => {
                if *max == 0 || max < min {
                    return Err(format!(
                        "step {}: repeat needs 1 <= max and min <= max",
                        i + 1
                    ));
                }
                if *max > MAX_UNROLL {
                    return Err(format!(
                        "step {}: repeat max can be at most {MAX_UNROLL}",
                        i + 1
                    ));
                }
                let mut exits = Vec::new();
                if *min == 0 {
                    exits.push(cur);
                }
                for k in 1..=*max {
                    let next = new_state(&mut states)?;
                    states[cur].trans.push((step, next as u16));
                    cur = next;
                    if k >= *min {
                        exits.push(cur);
                    }
                }
                let end = new_state(&mut states)?;
                for x in exits {
                    states[x].eps.push(end as u16);
                }
                cur = end;
            }
            Some(RepeatSpec { min, max: None }) => {
                if *min > MAX_UNROLL {
                    return Err(format!(
                        "step {}: repeat min can be at most {MAX_UNROLL}",
                        i + 1
                    ));
                }
                if *min == 0 {
                    // A fresh state, so the loop cannot mix with earlier steps.
                    let entry = new_state(&mut states)?;
                    states[cur].eps.push(entry as u16);
                    cur = entry;
                } else {
                    for _ in 0..*min {
                        let next = new_state(&mut states)?;
                        states[cur].trans.push((step, next as u16));
                        cur = next;
                    }
                }
                states[cur].trans.push((step, cur as u16));
                // Leave the loop through a fresh state so later steps cannot re-enter it.
                let end = new_state(&mut states)?;
                states[cur].eps.push(end as u16);
                cur = end;
            }
        }
    }

    let rev = reverse(&states);
    Ok(Rule {
        name: spec.name.clone(),
        start,
        steps,
        states,
        rev,
        accept: cur as u16,
    })
}

fn reverse(states: &[State]) -> Vec<State> {
    let mut rev: Vec<State> = (0..states.len()).map(|_| State::default()).collect();
    for (s, st) in states.iter().enumerate() {
        for &(step, t) in &st.trans {
            rev[t as usize].trans.push((step, s as u16));
        }
        for &t in &st.eps {
            rev[t as usize].eps.push(s as u16);
        }
    }
    rev
}

fn node_filter(
    types: &Option<OneOrMany>,
    attrs: &BTreeMap<String, CondSpec>,
    g: &Graph,
) -> Result<NodeFilter, String> {
    Ok(NodeFilter {
        types: types
            .as_ref()
            .map(|t| mask(&t.list(), g.types.len(), |x| g.types.get(x))),
        conds: conds(attrs, g)?,
    })
}

fn mask(names: &[&str], size: usize, id: impl Fn(&str) -> Option<u16>) -> Vec<bool> {
    let mut m = vec![false; size];
    for name in names {
        if let Some(i) = id(name) {
            m[i as usize] = true;
        }
    }
    m
}

fn conds(spec: &BTreeMap<String, CondSpec>, g: &Graph) -> Result<Vec<Cond>, String> {
    let mut out = Vec::new();
    for (name, c) in spec {
        let op = match c {
            CondSpec::Equals(v) => Op::Equals(v.clone()),
            CondSpec::Op(o) => match (&o.equals, &o.not, &o.contains) {
                (Some(v), None, None) => Op::Equals(v.clone()),
                (None, Some(v), None) => Op::Not(v.clone()),
                (None, None, Some(v)) => Op::Contains(v.clone()),
                _ => {
                    return Err(format!(
                        "condition on '{name}' needs exactly one of equals, not, contains"
                    ))
                }
            },
        };
        out.push(Cond {
            attr: g.attrs.get(name),
            op,
        });
    }
    Ok(out)
}
