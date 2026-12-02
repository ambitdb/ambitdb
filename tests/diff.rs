//! Checks `diff` and the backward walk it relies on.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use ambitdb::diff::{diff_from, diff_to, Diff};
use ambitdb::graph::{load_dir, Graph, NodeId};
use ambitdb::rules::{any_path, load_rules, parse_rules, Rule};
use ambitdb::time::parse_date;
use ambitdb::walk::Walker;

fn company() -> (Graph, Vec<Rule>) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/company");
    let g = load_dir(&dir).unwrap();
    let rules = load_rules(&dir.join("rules.toml"), &g).unwrap();
    (g, rules)
}

fn day(s: &str) -> Option<i32> {
    Some(parse_date(s).unwrap())
}

fn names(g: &Graph, list: &[ambitdb::diff::Change]) -> Vec<String> {
    let mut v: Vec<String> = list.iter().map(|c| g.name(c.node).to_string()).collect();
    v.sort();
    v
}

/// Each change as "name: cause kind, cause kind".
fn causes(g: &Graph, d: &Diff) -> Vec<String> {
    let mut v: Vec<String> = d
        .gained
        .iter()
        .map(|c| ('+', c))
        .chain(d.lost.iter().map(|c| ('-', c)))
        .map(|(sign, c)| {
            let kinds: Vec<&str> = c.causes.iter().map(|&e| g.kind_name(e)).collect();
            format!("{sign}{}: {}", g.name(c.node), kinds.join(", "))
        })
        .collect();
    v.sort();
    v
}

#[test]
fn deploy_key_gains_the_database_on_nov_17() {
    let (g, _) = company();
    let any = [any_path(&g)];
    let d = diff_from(
        &g,
        &any,
        g.find("key").unwrap(),
        day("2026-11-10"),
        day("2026-12-01"),
    );
    assert_eq!(
        causes(&g, &d),
        [
            "+Customer database: reads secrets",
            "+Secrets vault: reads secrets"
        ]
    );
    let vault = d
        .gained
        .iter()
        .find(|c| g.name(c.node) == "Secrets vault")
        .unwrap();
    assert_eq!(
        g.edge_start(vault.causes[0]),
        parse_date("2026-11-17").unwrap()
    );
}

#[test]
fn developer_loses_admin_on_nov_24() {
    let (g, _) = company();
    let any = [any_path(&g)];
    let d = diff_from(
        &g,
        &any,
        g.find("dev").unwrap(),
        day("2026-11-17"),
        day("2026-11-25"),
    );
    assert!(d.gained.is_empty());
    assert_eq!(
        causes(&g, &d),
        [
            "-Admin role: temporary admin",
            "-Backup bucket: temporary admin",
            "-Customer database: temporary admin"
        ]
    );
}

#[test]
fn who_gained_and_lost_a_path_to_the_database() {
    let (g, _) = company();
    let any = [any_path(&g)];
    let d = diff_to(
        &g,
        &any,
        g.find("db").unwrap(),
        day("2026-11-10"),
        None,
        100,
    );
    assert_eq!(names(&g, &d.gained), ["CI deploy key", "Deploy role"]);
    // The contractor joined the group the day the group lost admin, so never had a path.
    assert_eq!(names(&g, &d.lost), ["Developer", "Engineering group"]);
    assert_eq!((d.gained_total, d.lost_total), (2, 2));
}

#[test]
fn rules_apply_to_diff() {
    let (g, rules) = company();
    let public: Vec<Rule> = rules
        .into_iter()
        .filter(|r| r.name == "from-public")
        .collect();
    let d = diff_to(
        &g,
        &public,
        g.find("db").unwrap(),
        day("2026-11-10"),
        None,
        100,
    );
    // Only public things count as starts: the deploy key, not the deploy role.
    assert_eq!(names(&g, &d.gained), ["CI deploy key"]);
    assert!(d.lost.is_empty());
}

#[test]
fn limit_keeps_totals() {
    let (g, _) = company();
    let any = [any_path(&g)];
    let d = diff_to(&g, &any, g.find("db").unwrap(), day("2026-11-10"), None, 1);
    assert_eq!((d.gained.len(), d.gained_total), (1, 2));
    assert_eq!((d.lost.len(), d.lost_total), (1, 2));
}

/// For every target, the backward walk must find exactly the starts whose forward walk
/// reaches that target.
fn check_reverse_matches_forward(g: &Graph, rules: &[Rule], days: &[Option<i32>]) {
    let mut walker = Walker::new();
    for rule in rules {
        for &at in days {
            let mut reaching: Vec<BTreeSet<NodeId>> = vec![BTreeSet::new(); g.node_count()];
            for src in 0..g.node_count() as NodeId {
                for f in walker.run(g, rule, src, at, false) {
                    reaching[f.node as usize].insert(src);
                }
            }
            for dst in 0..g.node_count() as NodeId {
                let backward: BTreeSet<NodeId> =
                    walker.run_reverse(g, rule, dst, at).into_iter().collect();
                assert_eq!(
                    backward,
                    reaching[dst as usize],
                    "rule {} on {at:?}, target {}",
                    rule.name,
                    g.key(dst)
                );
            }
        }
    }
}

#[test]
fn backward_walk_matches_forward_on_the_example() {
    let (g, mut rules) = company();
    rules.push(any_path(&g));
    // A rule with a backward step, an optional step and a bounded repeat.
    rules.extend(
        parse_rules(
            r#"
            [[rule]]
            name = "mixed"
              [[rule.step]]
              dir = "in"
              repeat = { min = 0, max = 2 }
              [[rule.step]]
              kind = ["member of", "temporary admin", "uses"]
              [[rule.step]]
              repeat = { min = 1, max = 3 }
            "#,
            &g,
        )
        .unwrap(),
    );
    check_reverse_matches_forward(
        &g,
        &rules,
        &[
            None,
            day("2026-11-10"),
            day("2026-11-17"),
            day("2026-11-24"),
        ],
    );
}

#[test]
fn backward_walk_matches_forward_on_a_generated_company() {
    let dir: PathBuf = std::env::temp_dir().join(format!("ambitdb-diff-{}", std::process::id()));
    ambitdb::generate::generate(&dir, 300, 7).unwrap();
    let g = load_dir(&dir).unwrap();
    let rules = parse_rules(ambitdb::generate::RULES, &g).unwrap();
    check_reverse_matches_forward(&g, &rules, &[None, day("2026-06-01")]);
}
