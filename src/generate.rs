//! Builds a made-up company of any size, shaped like real identity data.
//!
//! People join groups. Groups sit inside other groups, up to 10 levels deep. Groups and keys are
//! assigned roles, roles and some keys have policies attached, policies contain permissions, and
//! permissions apply to resources. About 10% of connections have already ended, so dates matter.
//!
//! The output is deterministic for a given seed, so benchmark numbers can be reproduced.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

/// How many things of each type a company of `people` people gets.
pub struct Sizes {
    pub people: u64,
    pub keys: u64,
    pub groups: u64,
    pub roles: u64,
    pub policies: u64,
    pub permissions: u64,
    pub resources: u64,
}

impl Sizes {
    pub fn for_people(people: u64) -> Sizes {
        let people = people.max(10);
        let roles = (people / 20).max(5);
        Sizes {
            people,
            keys: people * 2,
            groups: (people / 10).max(10),
            roles,
            policies: roles * 2,
            permissions: (people / 2).max(20),
            resources: people,
        }
    }
}

/// Group nesting depth: groups are split into this many levels, and each group's parent is in
/// the level above, so the deepest chain is `LEVELS - 1` hops.
const LEVELS: u64 = 10;

/// First day connections can start (2026-01-01) and the spread of start days.
const FIRST_DAY: i32 = 20_454;
const START_SPREAD: u64 = 330;

pub struct Summary {
    pub nodes: u64,
    pub edges: u64,
}

/// Writes `nodes.csv`, `edges.csv` and `rules.toml` into `dir`.
pub fn generate(dir: &Path, people: u64, seed: u64) -> Result<Summary, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let s = Sizes::for_people(people);
    let mut rng = Rng::new(seed);

    let mut nodes = writer(&dir.join("nodes.csv"))?;
    let mut node_count = 0u64;
    let io = |e: std::io::Error| e.to_string();
    writeln!(nodes, "id,type,vendor,exposure").map_err(io)?;
    for i in 0..s.people {
        writeln!(nodes, "p{i},person,,").map_err(io)?;
    }
    for i in 0..s.keys {
        let vendor = ["aws", "aws", "okta", "github", "gcp"][rng.below(5) as usize];
        let exposure = if rng.chance(0.01) { "public" } else { "" };
        writeln!(nodes, "k{i},key,{vendor},{exposure}").map_err(io)?;
    }
    for (prefix, kind, n) in [
        ("g", "group", s.groups),
        ("r", "role", s.roles),
        ("pol", "policy", s.policies),
        ("perm", "permission", s.permissions),
        ("res", "resource", s.resources),
    ] {
        for i in 0..n {
            writeln!(nodes, "{prefix}{i},{kind},,").map_err(io)?;
        }
        node_count += n;
    }
    node_count += s.people + s.keys;
    nodes.flush().map_err(io)?;

    // Dates come from their own generator, so changing them never changes the shape.
    let mut out = EdgeWriter {
        w: writer(&dir.join("edges.csv"))?,
        count: 0,
        rng: Rng::new(seed ^ 0x5eed_da7e),
        usage: Rng::new(seed ^ 0x05ed_1a57),
    };
    writeln!(out.w, "from,to,kind,start,end,is_creator,last_used").map_err(io)?;

    // People join about 3 groups each; some groups are much more popular than others.
    for p in 0..s.people {
        for _ in 0..1 + rng.below(5) {
            let g = rng.skewed(s.groups);
            out.edge("p", p, "g", g, "member of", "")?;
        }
    }

    // Group nesting. A group in level L > 0 has a parent in level L - 1; a few have a second
    // parent anywhere above, and a very few point downward, which makes loops.
    let level_size = s.groups.div_ceil(LEVELS);
    for g in level_size.min(s.groups)..s.groups {
        let level = g / level_size;
        if rng.chance(0.9) {
            let parent = (level - 1) * level_size + rng.below(level_size);
            out.edge("g", g, "g", parent, "child of", "")?;
        }
        if rng.chance(0.03) {
            let parent = rng.below(level * level_size);
            out.edge("g", g, "g", parent, "child of", "")?;
        }
        if rng.chance(0.005) {
            let other = rng.below(s.groups);
            if other != g {
                out.edge("g", g, "g", other, "child of", "")?;
            }
        }
    }

    // About 1.5 roles per group.
    for g in 0..s.groups {
        for _ in 0..1 + rng.below(2) {
            out.edge("g", g, "r", rng.below(s.roles), "assigned", "")?;
        }
    }

    // Keys: one creator, one or two roles, and sometimes a policy attached directly.
    for k in 0..s.keys {
        out.edge("k", k, "p", rng.below(s.people), "owned by", "true")?;
        for _ in 0..1 + rng.below(2) {
            out.edge("k", k, "r", rng.below(s.roles), "uses", "")?;
        }
        if rng.chance(0.3) {
            out.edge("k", k, "pol", rng.below(s.policies), "attached", "")?;
        }
    }

    // Two policies per role, ten permissions per policy, one to three resources per permission.
    for r in 0..s.roles {
        for _ in 0..2 {
            out.edge("r", r, "pol", rng.below(s.policies), "attached", "")?;
        }
    }
    for p in 0..s.policies {
        for _ in 0..10 {
            out.edge("pol", p, "perm", rng.skewed(s.permissions), "contains", "")?;
        }
    }
    for p in 0..s.permissions {
        for _ in 0..1 + rng.below(3) {
            out.edge("perm", p, "res", rng.below(s.resources), "on", "")?;
        }
    }
    out.w.flush().map_err(io)?;

    std::fs::write(dir.join("rules.toml"), RULES)
        .map_err(|e| format!("cannot write rules.toml: {e}"))?;
    Ok(Summary {
        nodes: node_count,
        edges: out.count,
    })
}

/// Which permissions each key and person holds, in four path shapes.
pub const RULES: &str = r#"# Rules for a generated company: which permissions each key and person holds.

# A policy attached straight to a key.
[[rule]]
name = "key-policy"
start = { type = "key" }
  [[rule.step]]
  kind = "attached"
  to = "policy"
  [[rule.step]]
  kind = "contains"
  to = "permission"

# A key that uses a role.
[[rule]]
name = "key-role"
start = { type = "key" }
  [[rule.step]]
  kind = "uses"
  to = "role"
  [[rule.step]]
  kind = "attached"
  to = "policy"
  [[rule.step]]
  kind = "contains"
  to = "permission"

# A person, through their groups and every parent group up to 10 levels, to the groups' roles.
[[rule]]
name = "person-groups"
start = { type = "person" }
  [[rule.step]]
  kind = "member of"
  to = "group"
  [[rule.step]]
  kind = "child of"
  to = "group"
  repeat = { min = 0, max = 10 }
  [[rule.step]]
  kind = "assigned"
  to = "role"
  [[rule.step]]
  kind = "attached"
  to = "policy"
  [[rule.step]]
  kind = "contains"
  to = "permission"

# An AWS key inherits what the person who created it can do through their groups.
[[rule]]
name = "aws-key-creator"
start = { type = "key", where = { vendor = "aws" } }
  [[rule.step]]
  kind = "owned by"
  to = "person"
  where = { is_creator = "true" }
  [[rule.step]]
  kind = "member of"
  to = "group"
  [[rule.step]]
  kind = "child of"
  to = "group"
  repeat = { min = 0, max = 10 }
  [[rule.step]]
  kind = "assigned"
  to = "role"
  [[rule.step]]
  kind = "attached"
  to = "policy"
  [[rule.step]]
  kind = "contains"
  to = "permission"
"#;

struct EdgeWriter {
    w: BufWriter<File>,
    count: u64,
    rng: Rng,
    /// Draws `last_used` days; its own generator, so usage never changes the shape or the dates.
    usage: Rng,
}

impl EdgeWriter {
    /// Writes one connection with a random start day; about 10% have already ended.
    fn edge(
        &mut self,
        fp: &str,
        f: u64,
        tp: &str,
        t: u64,
        kind: &str,
        is_creator: &str,
    ) -> Result<(), String> {
        let start = FIRST_DAY + self.rng.below(START_SPREAD) as i32;
        let end = if self.rng.chance(0.1) {
            crate::time::format_date(start + 1 + self.rng.below(60) as i32)
        } else {
            String::new()
        };
        // Keys record when they last used a role or policy: some never, the rest on a day
        // between their start and the end of the generated year.
        let last_used = if kind == "uses" || kind == "attached" {
            if self.usage.chance(0.2) {
                "never".to_string()
            } else {
                let span = (FIRST_DAY + START_SPREAD as i32 + 30 - start).max(1) as u64;
                crate::time::format_date(start + self.usage.below(span) as i32)
            }
        } else {
            String::new()
        };
        writeln!(
            self.w,
            "{fp}{f},{tp}{t},{kind},{},{end},{is_creator},{last_used}",
            crate::time::format_date(start)
        )
        .map_err(|e| e.to_string())?;
        self.count += 1;
        Ok(())
    }
}

fn writer(path: &Path) -> Result<BufWriter<File>, String> {
    File::create(path)
        .map(|f| BufWriter::with_capacity(1 << 20, f))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// SplitMix64: small, fast and good enough for test data.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A whole number in `0..n`.
    fn below(&mut self, n: u64) -> u64 {
        ((self.next() as u128 * n as u128) >> 64) as u64
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn chance(&mut self, p: f64) -> bool {
        self.unit() < p
    }

    /// A whole number in `0..n` where small numbers are much more likely: popular groups and
    /// common permissions.
    fn skewed(&mut self, n: u64) -> u64 {
        let x = self.unit();
        ((x * x * n as f64) as u64).min(n - 1)
    }
}
