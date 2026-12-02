//! Checks the engine against the made-up company in `tests/fixtures/company`, where every answer
//! can be worked out by hand.

use std::path::Path;

use ambitdb::graph::{load_dir, Graph, GraphBuilder};
use ambitdb::rules::{any_path, load_rules, parse_rules, Rule};
use ambitdb::time::{parse_date, NEVER_END, NEVER_START};
use ambitdb::walk::{render_path, Walker};

fn company() -> Graph {
    load_dir(Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/company"
    )))
    .unwrap()
}

fn company_rules(g: &Graph) -> Vec<Rule> {
    load_rules(
        Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/company/rules.toml"
        )),
        g,
    )
    .unwrap()
}

fn rule<'a>(rules: &'a [Rule], name: &str) -> &'a Rule {
    rules.iter().find(|r| r.name == name).unwrap()
}

/// Sorted display names of everything `from` reaches.
fn reach(g: &Graph, r: &Rule, from: &str, at: Option<&str>) -> Vec<String> {
    let src = g.find(from).unwrap();
    let at = at.map(|d| parse_date(d).unwrap());
    let mut names: Vec<String> = Walker::new()
        .run(g, r, src, at, false)
        .into_iter()
        .map(|f| g.name(f.node).to_string())
        .collect();
    names.sort();
    names
}

fn sorted(v: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = v.iter().map(|s| s.to_string()).collect();
    v.sort();
    v
}

#[test]
fn loads_everything() {
    let g = company();
    assert_eq!(g.node_count(), 11);
    assert_eq!(g.edge_count(), 10);
    assert_eq!(g.skipped_edges, 0);
}

#[test]
fn deploy_key_today() {
    let g = company();
    let r = any_path(&g);
    assert_eq!(
        reach(&g, &r, "CI deploy key", None),
        sorted(&[
            "Deploy role",
            "Build server",
            "Secrets vault",
            "Customer database"
        ])
    );
}

#[test]
fn deploy_key_before_the_vault_connection() {
    let g = company();
    let r = any_path(&g);
    assert_eq!(
        reach(&g, &r, "key", Some("2026-11-10")),
        sorted(&["Deploy role", "Build server"])
    );
    // The vault connection starts on Nov 17, so it is alive on that day.
    assert_eq!(reach(&g, &r, "key", Some("2026-11-17")).len(), 4);
}

#[test]
fn temporary_admin_window() {
    let g = company();
    let r = any_path(&g);
    let during = sorted(&[
        "Engineering group",
        "Admin role",
        "Customer database",
        "Backup bucket",
        "Source code",
    ]);
    assert_eq!(reach(&g, &r, "Developer", Some("2026-11-17")), during);
    // The admin connection ends on Nov 24: on that day it is already gone.
    assert_eq!(
        reach(&g, &r, "Developer", Some("2026-11-24")),
        sorted(&["Engineering group", "Source code"])
    );
    assert_eq!(
        reach(&g, &r, "Developer", None),
        sorted(&["Engineering group", "Source code"])
    );
}

#[test]
fn contractor_never_had_admin() {
    let g = company();
    let r = any_path(&g);
    assert!(reach(&g, &r, "Contractor", Some("2026-11-17")).is_empty());
    assert_eq!(
        reach(&g, &r, "Contractor", None),
        sorted(&["Engineering group", "Source code"])
    );
}

#[test]
fn path_is_explained() {
    let g = company();
    let r = any_path(&g);
    let src = g.find("key").unwrap();
    let db = g.find("db").unwrap();
    let found = Walker::new().run(&g, &r, src, None, true);
    let hit = found.iter().find(|f| f.node == db).unwrap();
    assert_eq!(
        render_path(&g, src, hit.path.as_ref().unwrap()),
        "CI deploy key -[uses]-> Deploy role -[reads secrets]-> Secrets vault -[holds password]-> Customer database"
    );
}

#[test]
fn rule_through_a_role() {
    let g = company();
    let rules = company_rules(&g);
    let r = rule(&rules, "through-a-role");
    // The key goes straight into a role.
    assert_eq!(
        reach(&g, r, "key", None),
        sorted(&[
            "Deploy role",
            "Build server",
            "Secrets vault",
            "Customer database"
        ])
    );
    // The developer needs the group, then the temporary admin role. Source code is reached
    // through the group alone, not through a role, so it does not count.
    assert_eq!(
        reach(&g, r, "dev", Some("2026-11-17")),
        sorted(&["Admin role", "Customer database", "Backup bucket"])
    );
    assert!(reach(&g, r, "dev", None).is_empty());
    // A database is not a key or a person, so the rule does not start from it.
    assert!(reach(&g, r, "db", None).is_empty());
}

#[test]
fn rule_walking_backward() {
    let g = company();
    let rules = company_rules(&g);
    let r = rule(&rules, "into-the-database");
    assert_eq!(
        reach(&g, r, "db", None),
        sorted(&[
            "Secrets vault",
            "Admin role",
            "Deploy role",
            "CI deploy key"
        ])
    );
    assert_eq!(
        reach(&g, r, "db", Some("2026-11-10")),
        sorted(&[
            "Secrets vault",
            "Admin role",
            "Engineering group",
            "Developer"
        ])
    );
}

#[test]
fn rule_start_filter_on_attribute() {
    let g = company();
    let rules = company_rules(&g);
    let r = rule(&rules, "from-public");
    assert_eq!(reach(&g, r, "key", None).len(), 4);
    assert!(reach(&g, r, "dev", None).is_empty());
}

/// A chain a -> b -> c -> d -> e, plus a loop e -> a.
fn chain() -> Graph {
    let mut b = GraphBuilder::default();
    for k in ["a", "b", "c", "d", "e"] {
        b.add_node(k, "group", None, vec![]).unwrap();
    }
    let creator = b.attrs.intern("is_creator").unwrap();
    for (f, t) in [("a", "b"), ("b", "c"), ("c", "d"), ("d", "e"), ("e", "a")] {
        let attrs = if f == "a" {
            vec![(creator, "true".to_string())]
        } else {
            vec![]
        };
        assert!(b
            .add_edge(f, t, "parent", NEVER_START, NEVER_END, attrs)
            .unwrap());
    }
    assert!(!b
        .add_edge("a", "missing", "parent", NEVER_START, NEVER_END, vec![])
        .unwrap());
    b.build()
}

#[test]
fn bounded_repeat_stops_at_max() {
    let g = chain();
    let rules = parse_rules(
        r#"
        [[rule]]
        name = "two-levels"
          [[rule.step]]
          kind = "parent"
          repeat = { min = 1, max = 2 }
        "#,
        &g,
    )
    .unwrap();
    assert_eq!(reach(&g, &rules[0], "a", None), sorted(&["b", "c"]));
}

#[test]
fn unbounded_repeat_survives_loops() {
    let g = chain();
    let r = any_path(&g);
    assert_eq!(reach(&g, &r, "a", None), sorted(&["b", "c", "d", "e"]));
    assert_eq!(g.skipped_edges, 1);
}

#[test]
fn edge_and_node_conditions() {
    let g = chain();
    let rules = parse_rules(
        r#"
        [[rule]]
        name = "creator-only"
          [[rule.step]]
          where = { is_creator = "true" }

        [[rule]]
        name = "not-creator"
          [[rule.step]]
          where = { is_creator = { not = "true" } }
        "#,
        &g,
    )
    .unwrap();
    assert_eq!(reach(&g, &rules[0], "a", None), sorted(&["b"]));
    assert!(reach(&g, &rules[0], "b", None).is_empty());
    // A missing attribute passes a `not` test.
    assert_eq!(reach(&g, &rules[1], "b", None), sorted(&["c"]));
    assert!(reach(&g, &rules[1], "a", None).is_empty());
}

#[test]
fn rule_file_errors_are_clear() {
    let g = chain();
    let err = parse_rules("[[rule]]\nname = \"x\"\n", &g).err().unwrap();
    assert!(err.contains("at least one"), "{err}");
    let err = parse_rules(
        "[[rule]]\nname = \"x\"\n[[rule.step]]\nrepeat = { min = 3, max = 2 }\n",
        &g,
    )
    .err()
    .unwrap();
    assert!(err.contains("min <= max"), "{err}");
    let err = parse_rules(
        "[[rule]]\nname = \"x\"\n[[rule.step]]\nkinds = \"typo\"\n",
        &g,
    )
    .err()
    .unwrap();
    assert!(err.contains("kinds"), "{err}");
}
