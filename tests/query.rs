//! Checks the query language, the session's answers, and the serve protocol.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ambitdb::graph::load_dir;
use ambitdb::query::{parse, Collect, Query, Session, Value};
use ambitdb::time::parse_date;

fn company() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/company")
}

fn session() -> Session {
    Session::open(&company(), None).unwrap()
}

fn ask(s: &mut Session, q: &str) -> Collect {
    let mut c = Collect::default();
    s.execute(q, &mut c).unwrap().expect("an answer");
    c
}

/// One column of an answer, as display text, sorted.
fn column(c: &Collect, name: &str) -> Vec<String> {
    let i = c.cols.iter().position(|col| col.name == name).unwrap();
    let mut v: Vec<String> = c.rows.iter().map(|r| r[i].display()).collect();
    v.sort();
    v
}

#[test]
fn parses_words_in_any_order_and_case() {
    let day = Some(parse_date("2026-11-10").unwrap());
    let want = Query::Reach {
        from: "CI deploy key".into(),
        at: day,
        why: true,
        rule: None,
    };
    for q in [
        r#"reach from "CI deploy key" at 2026-11-10 why"#,
        r#"REACH why AT 2026-11-10 FROM 'CI deploy key'"#,
        r#"reach from "CI deploy key" at 2026-11-10 why; -- trailing comment"#,
    ] {
        assert_eq!(parse(q).unwrap(), Some(want.clone()), "{q}");
    }
    assert_eq!(parse("   ").unwrap(), None);
    assert_eq!(parse("-- just a comment").unwrap(), None);
    assert_eq!(
        parse(r#"reach from "Ada ""the key"" Lovelace""#).unwrap(),
        Some(Query::Reach {
            from: "Ada \"the key\" Lovelace".into(),
            at: None,
            why: false,
            rule: None
        })
    );
    assert_eq!(
        parse("reach from Zoë—clé").unwrap(),
        Some(Query::Reach {
            from: "Zoë—clé".into(),
            at: None,
            why: false,
            rule: None
        })
    );
}

#[test]
fn explains_mistakes() {
    for (q, says) in [
        ("reach", "reach needs 'from'"),
        ("reach key", "'key' is not understood here"),
        ("reach from", "'from' needs a value"),
        ("reach from key at yesterday", "bad date"),
        (
            "reach from key at 2026-11-10 at 2026-11-11",
            "appears twice",
        ),
        ("diff since 2026-11-10", "needs 'from', 'to', or both"),
        ("pairs limit many", "whole number"),
        ("reach from \"key", "not closed"),
        ("delete everything", "unknown command"),
        ("use rules", "use rules \"path"),
    ] {
        let err = parse(q).unwrap_err();
        assert!(err.contains(says), "{q}: {err}");
    }
}

#[test]
fn answers_match_the_engine() {
    let mut s = session();
    let c = ask(&mut s, "reach from key at 2026-11-10");
    assert_eq!(column(&c, "name"), ["Build server", "Deploy role"]);

    let c = ask(&mut s, "paths from key to db");
    assert_eq!(c.rows.len(), 3);
    assert_eq!(c.rows[1][4], Value::Date(parse_date("2026-11-17").unwrap()));
    assert_eq!(c.rows[1][5], Value::Null);

    let c = ask(&mut s, "diff since 2026-11-10 to db");
    assert_eq!(column(&c, "id"), ["deploy", "dev", "eng", "key"]);
    assert!(
        c.rows
            .iter()
            .any(|r| r[0] == Value::Text("lost".into())
                && r[5].display().contains("ended 2026-11-24"))
    );

    let c = ask(
        &mut s,
        "diff since 2026-11-17 until 2026-11-25 from dev to db",
    );
    assert_eq!(column(&c, "change"), ["lost"]);
}

#[test]
fn rules_change_for_later_queries() {
    let mut s = session();
    let rules = company().join("rules.toml");
    let c = ask(&mut s, &format!("use rules \"{}\"", rules.display()));
    assert_eq!(
        column(&c, "rule"),
        ["from-public", "into-the-database", "through-a-role"]
    );
    let c = ask(&mut s, "reach from dev at 2026-11-17 rule through-a-role");
    assert_eq!(
        column(&c, "name"),
        ["Admin role", "Backup bucket", "Customer database"]
    );
    let mut c = Collect::default();
    assert!(s
        .execute("reach from dev rule typo", &mut c)
        .unwrap_err()
        .contains("through-a-role"));
    ask(&mut s, "use rules none");
    assert_eq!(
        column(&ask(&mut s, "reach from key"), "rules"),
        ["any", "any", "any", "any"]
    );
}

#[test]
fn pairs_rows_match_the_count_and_the_limit() {
    let dir = std::env::temp_dir().join(format!("ambitdb-query-{}", std::process::id()));
    ambitdb::generate::generate(&dir, 200, 3).unwrap();
    let mut s = Session::open(&dir, Some(&dir.join("rules.toml"))).unwrap();
    let count = ask(&mut s, "pairs count");
    let all = ask(&mut s, "pairs");
    assert_eq!(count.rows[0][1], Value::Int(all.rows.len() as i64));
    let some = ask(&mut s, "pairs limit 25");
    assert_eq!(some.rows, all.rows[..25]);
    // The same as walking every start by hand.
    let g = load_dir(&dir).unwrap();
    assert_eq!(
        count.rows[0][0],
        Value::Int(ambitdb::batch::starting_points(&g, &s.rules).len() as i64)
    );
}

/// Runs `ambitdb serve` with the given input lines and returns its output lines.
fn serve(lines: &[&str]) -> Vec<serde_json::Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ambitdb"))
        .arg("serve")
        .arg(company())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for l in lines {
        writeln!(stdin, "{l}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn serve_frames_every_answer() {
    let out = serve(&[
        "reach from key at 2026-11-10",
        "reach from nobody",
        "",
        "paths from key to db",
    ]);
    assert_eq!(out[0]["protocol"], 1);
    assert_eq!(out[0]["things"], 11);
    // reach: columns, 2 rows, end
    assert_eq!(out[1]["columns"][0]["name"], "id");
    assert_eq!(out[2][0], "deploy");
    assert_eq!(out[4]["end"], true);
    assert_eq!(out[4]["rows"], 2);
    // error: one line
    assert!(out[5]["error"].as_str().unwrap().contains("nobody"));
    // empty line: an end line with no columns
    assert_eq!(out[6]["rows"], 0);
    // paths: typed columns, dates as text, missing dates as null
    assert_eq!(out[7]["columns"][4]["type"], "date");
    assert_eq!(out[9][4], "2026-11-17");
    assert!(out[9][5].is_null());
    assert_eq!(out.len(), 12);
}

#[test]
fn list_shows_one_type_or_kind() {
    let mut s = session();
    let c = ask(&mut s, "list things person");
    assert_eq!(column(&c, "id"), ["con", "dev"]);
    assert_eq!(column(&c, "attributes"), ["", "exposure=public"]);

    let c = ask(&mut s, "list connections \"member of\"");
    assert_eq!(column(&c, "from"), ["con", "dev"]);
    // On Nov 20 the contractor had not joined yet.
    let c = ask(&mut s, "list connections \"member of\" at 2026-11-20");
    assert_eq!(column(&c, "from"), ["dev"]);
    // Ended connections keep their end day.
    let c = ask(&mut s, "list connections \"temporary admin\"");
    assert_eq!(c.rows[0][4], Value::Date(parse_date("2026-11-24").unwrap()));

    let mut c = Collect::default();
    let o = s
        .execute("list things role limit 1", &mut c)
        .unwrap()
        .unwrap();
    assert_eq!(c.rows.len(), 1);
    assert_eq!(o.note.as_deref(), Some("2 things of role, showing 1"));

    let mut c = Collect::default();
    let err = s.execute("list things nobody", &mut c).unwrap_err();
    assert!(err.contains("not found") && err.contains("person"), "{err}");
    for bad in [
        "list",
        "list things",
        "list rows key",
        "list things key at 2026-01-01",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn list_shows_the_things_of_a_type_and_the_connections_of_a_kind() {
    let mut s = session();
    let c = ask(&mut s, "list things person");
    assert_eq!(column(&c, "id"), ["con", "dev"]);
    assert_eq!(column(&c, "attributes"), ["", "exposure=public"]);

    let c = ask(&mut s, r#"list connections "member of""#);
    assert_eq!(column(&c, "from"), ["con", "dev"]);
    // On Nov 20 the contractor had not joined yet.
    let c = ask(&mut s, r#"list connections "member of" at 2026-11-20"#);
    assert_eq!(column(&c, "from"), ["dev"]);
    let c = ask(&mut s, "list connections \"temporary admin\"");
    assert_eq!(c.rows[0][4], Value::Date(parse_date("2026-11-24").unwrap()));

    assert_eq!(ask(&mut s, "list things person limit 1").rows.len(), 1);
    let mut c = Collect::default();
    let err = s.execute("list things nobody", &mut c).unwrap_err();
    assert!(err.contains("not found") && err.contains("person"), "{err}");
    for bad in [
        "list",
        "list things",
        "list stuff key",
        "list things key at 2026-01-01",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}

/// Rows of an answer as (id, int column) pairs, in order.
fn ranked(c: &Collect, value: &str) -> Vec<(String, i64)> {
    let id = c.cols.iter().position(|col| col.name == "id").unwrap();
    let v = c.cols.iter().position(|col| col.name == value).unwrap();
    c.rows
        .iter()
        .map(|r| match &r[v] {
            Value::Int(n) => (r[id].display(), *n),
            other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn top_identities_ranks_by_reach_and_by_depth() {
    let mut s = session();
    let c = ask(&mut s, "top identities limit 4");
    assert_eq!(
        ranked(&c, "reach"),
        [
            ("key".into(), 4),
            ("deploy".into(), 3),
            ("con".into(), 2),
            ("dev".into(), 2)
        ]
    );
    assert_eq!(ranked(&c, "longest path")[0], ("key".into(), 3)); // key -> deploy -> vault -> db

    let c = ask(&mut s, "top identities by depth limit 1");
    assert_eq!(ranked(&c, "longest path"), [("key".into(), 3)]);

    // On Nov 17 the developer had temporary admin, so reached more, through longer paths.
    let c = ask(&mut s, "top identities type person at 2026-11-17");
    assert_eq!(ranked(&c, "reach"), [("dev".into(), 5), ("con".into(), 0)]);
    assert_eq!(ranked(&c, "longest path")[0], ("dev".into(), 3));
}

#[test]
fn top_targets_ranks_by_exposure() {
    let mut s = session();
    let c = ask(&mut s, "top targets type database");
    assert_eq!(ranked(&c, "exposure"), [("db".into(), 4)]);
    assert_eq!(column(&c, "share"), ["36.4%"]);
    let c = ask(&mut s, "top targets at 2026-11-17 limit 2");
    assert_eq!(
        ranked(&c, "exposure"),
        [("db".into(), 6), ("bucket".into(), 3)]
    );

    for (bad, says) in [
        ("top", "top identities"),
        ("top people", "top identities"),
        ("top identities by size", "reach or depth"),
        ("top targets by reach", "not understood"),
        ("top identities type nobody", "not found"),
    ] {
        let mut c = Collect::default();
        let err = s.execute(bad, &mut c).err().unwrap_or_default();
        assert!(err.contains(says), "{bad}: {err}");
    }
}

/// On a generated company with nested groups, every ranking must agree with simpler ways of
/// computing the same numbers: walking each identity by itself, measuring each returned path,
/// and walking backward from each target.
#[test]
fn rankings_agree_with_independent_computations() {
    let dir = std::env::temp_dir().join(format!("ambitdb-top-{}", std::process::id()));
    ambitdb::generate::generate(&dir, 300, 11).unwrap();
    let rules_path = dir.join("rules.toml");
    let mut s = Session::open(&dir, Some(&rules_path)).unwrap();
    let g = load_dir(&dir).unwrap();
    let rules = ambitdb::rules::load_rules(&rules_path, &g).unwrap();
    let starts = ambitdb::batch::starting_points(&g, &rules);
    let mut w = ambitdb::walk::Walker::new();

    // Reach and longest path, by walking each identity with paths.
    let mut expect: Vec<(String, i64, i64)> = starts
        .iter()
        .map(|&src| {
            let mut best: std::collections::HashMap<u32, usize> = Default::default();
            for r in &rules {
                for f in w.run(&g, r, src, None, true) {
                    let len = f.path.as_ref().unwrap().len();
                    assert_eq!(len, f.hops as usize, "hops must equal the path's length");
                    let e = best.entry(f.node).or_insert(len);
                    *e = (*e).min(len);
                }
            }
            (
                g.key(src).to_string(),
                best.len() as i64,
                best.values().copied().max().unwrap_or(0) as i64,
            )
        })
        .collect();
    expect.sort_by(|a, b| (b.1, b.2).cmp(&(a.1, a.2)).then(a.0.cmp(&b.0)));
    let c = ask(&mut s, "top identities limit 50");
    let got: Vec<(String, i64, i64)> = ranked(&c, "reach")
        .into_iter()
        .zip(ranked(&c, "longest path"))
        .map(|((id, reach), (_, longest))| (id, reach, longest))
        .collect();
    assert_eq!(got, expect[..50]);
    assert!(got[0].2 >= 5, "nested groups make long paths: {:?}", got[0]);

    // Exposure, by walking backward from each of the top targets.
    let c = ask(&mut s, "top targets limit 25");
    for (target, exposure) in ranked(&c, "exposure") {
        let dst = g.find(&target).unwrap();
        let mut reaching = std::collections::HashSet::new();
        for r in &rules {
            reaching.extend(w.run_reverse(&g, r, dst, None));
        }
        assert_eq!(exposure, reaching.len() as i64, "exposure of {target}");
    }
}

#[test]
fn find_connects_two_groups_of_things() {
    let mut s = session();
    let c = ask(
        &mut s,
        "find from where exposure=public to type database why",
    );
    assert_eq!(column(&c, "from"), ["key"]);
    assert_eq!(ranked_pairs(&c), [("key".into(), "db".into(), 3)]);
    assert!(column(&c, "path")[0].ends_with("-[holds password]-> Customer database"));

    // Conditions: contains ignores case; != keeps things without the attribute.
    let c = ask(
        &mut s,
        "find from type person to where name~ADMIN at 2026-11-17",
    );
    assert_eq!(ranked_pairs(&c), [("dev".into(), "admin".into(), 2)]);
    let c = ask(
        &mut s,
        "find from type person where exposure!=public to type role at 2026-11-17",
    );
    assert_eq!(column(&c, "from"), ["dev"]);
    let c = ask(
        &mut s,
        "find from where type=x and exposure=public to type database",
    );
    assert!(c.rows.is_empty(), "every condition must hold");
    let c = ask(
        &mut s,
        r#"find from "CI deploy key" to where name~"customer data" count"#,
    );
    assert_eq!(c.rows, [vec![Value::Int(1), Value::Int(1), Value::Int(1)]]);
    // An empty end means anything.
    let c = ask(&mut s, "find from key to count");
    assert_eq!(c.rows[0][0], Value::Int(4));

    for (bad, says) in [
        ("find to type database", "find from SELECTOR to SELECTOR"),
        ("find from type key", "find from SELECTOR to SELECTOR"),
        ("find from type nope to type database", "not found"),
        (
            "find from where exposure to type database",
            "is not a condition",
        ),
        ("find from where =x to type database", "needs an attribute"),
        ("find from key what to db", "not understood"),
    ] {
        let mut c = Collect::default();
        let err = s.execute(bad, &mut c).err().unwrap_or_default();
        assert!(err.contains(says), "{bad}: {err}");
    }
}

fn ranked_pairs(c: &Collect) -> Vec<(String, String, i64)> {
    let i = |n: &str| c.cols.iter().position(|col| col.name == n).unwrap();
    c.rows
        .iter()
        .map(|r| match &r[i("hops")] {
            Value::Int(h) => (r[i("from")].display(), r[i("to")].display(), *h),
            v => panic!("{v:?}"),
        })
        .collect()
}

/// `find` over a generated company must give exactly the pairs `pairs` gives for the same ends,
/// and with `why` every path must be as long as its hop count.
#[test]
fn find_agrees_with_pairs() {
    let dir = std::env::temp_dir().join(format!("ambitdb-find-{}", std::process::id()));
    ambitdb::generate::generate(&dir, 200, 5).unwrap();
    let mut s = Session::open(&dir, Some(&dir.join("rules.toml"))).unwrap();
    let g = load_dir(&dir).unwrap();
    let vendor = |id: &str| {
        let a = g.attrs.get("vendor").unwrap();
        g.node_attr(g.find(id).unwrap(), a).map(str::to_string)
    };

    let all = ask(&mut s, "pairs");
    let mut expect: Vec<(String, String)> = all
        .rows
        .iter()
        .map(|r| (r[0].display(), r[1].display()))
        .filter(|(from, _)| from.starts_with('k') && vendor(from).as_deref() == Some("aws"))
        .collect();
    expect.sort();
    let c = ask(
        &mut s,
        "find from type key where vendor=aws to type permission limit 1000000",
    );
    let mut got: Vec<(String, String)> = c
        .rows
        .iter()
        .map(|r| (r[0].display(), r[2].display()))
        .collect();
    got.sort();
    assert_eq!(got, expect);

    let c = ask(
        &mut s,
        "find from type key where vendor=aws to type permission why limit 300",
    );
    let (hops, path) = (
        c.cols.iter().position(|col| col.name == "hops").unwrap(),
        c.cols.iter().position(|col| col.name == "path").unwrap(),
    );
    for row in &c.rows {
        // Each connection in a path is written "-[kind]->" or "<-[kind]-".
        let connections = row[path].display().matches("-[").count() as i64;
        assert_eq!(
            Value::Int(connections),
            row[hops],
            "{}",
            row[path].display()
        );
    }
}

/// (group, identities, of all) rows of an exposure answer.
fn exposure_rows(c: &Collect) -> Vec<(String, i64, i64)> {
    c.rows
        .iter()
        .map(|r| match (&r[1], &r[2]) {
            (Value::Int(n), Value::Int(of)) => (r[0].display(), *n, *of),
            other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn exposure_counts_who_can_reach_a_thing() {
    let mut s = session();
    let c = ask(&mut s, "exposure of db");
    let names: Vec<&str> = c.cols.iter().map(|c| c.name).collect();
    assert_eq!(names, ["group", "identities", "of all", "share"]);
    let rows = exposure_rows(&c);
    assert_eq!(
        rows.iter().map(|r| r.1).sum::<i64>(),
        4,
        "same as top targets"
    );
    assert_eq!(rows[0], ("role".into(), 2, 2));
    assert_eq!(c.rows[0][3].display(), "100.0%");

    // Grouped by an attribute; things without it are "(none)".
    let rows = exposure_rows(&ask(&mut s, "exposure of db by exposure"));
    assert_eq!(rows, [("(none)".into(), 3, 9), ("public".into(), 1, 2)]);

    // On an earlier day the temporary admin grant was still there.
    let earlier = exposure_rows(&ask(&mut s, "exposure of db at 2026-11-17"));
    assert_eq!(earlier.iter().map(|r| r.1).sum::<i64>(), 6);
    assert!(earlier.contains(&("person".into(), 1, 2)));

    assert!(parse("exposure by type")
        .unwrap_err()
        .contains("needs 'of'"));
    let mut c = Collect::default();
    assert!(s.execute("exposure of nobody", &mut c).is_err());
}

#[test]
fn exposure_agrees_with_forward_walks() {
    let dir = std::env::temp_dir().join(format!("ambitdb-exposure-{}", std::process::id()));
    ambitdb::generate::generate(&dir, 200, 5).unwrap();
    let rules_path = dir.join("rules.toml");
    let mut s = Session::open(&dir, Some(&rules_path)).unwrap();
    let g = load_dir(&dir).unwrap();
    let rules = ambitdb::rules::load_rules(&rules_path, &g).unwrap();
    let starts = ambitdb::batch::starting_points(&g, &rules);
    let mut w = ambitdb::walk::Walker::new();

    // What each identity reaches, walking forward.
    let reaches: Vec<(u32, std::collections::HashSet<u32>)> = starts
        .iter()
        .map(|&src| {
            let mut all = std::collections::HashSet::new();
            for r in &rules {
                all.extend(w.run(&g, r, src, None, false).into_iter().map(|f| f.node));
            }
            (src, all)
        })
        .collect();
    let mut per_type: std::collections::HashMap<String, i64> = Default::default();
    for &src in &starts {
        *per_type.entry(g.type_name(src).to_string()).or_default() += 1;
    }

    let c = ask(&mut s, "top targets limit 10");
    for target in column(&c, "id") {
        let dst = g.find(&target).unwrap();
        let mut expect: std::collections::HashMap<String, i64> = Default::default();
        for (src, all) in &reaches {
            if all.contains(&dst) {
                *expect.entry(g.type_name(*src).to_string()).or_default() += 1;
            }
        }
        let got = exposure_rows(&ask(&mut s, &format!("exposure of \"{target}\"")));
        assert_eq!(got.len(), expect.len(), "groups for {target}");
        for (group, n, of) in got {
            assert_eq!(n, expect[&group], "{target} / {group}");
            assert_eq!(of, per_type[&group], "{group} total");
        }
    }
}

/// (id, access lost, identities) rows of a chokepoints answer.
fn choke_rows(c: &Collect) -> Vec<(String, i64, i64)> {
    c.rows
        .iter()
        .map(|r| match (&r[3], &r[4]) {
            (Value::Int(n), Value::Int(w)) => (r[0].display(), *n, *w),
            other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn chokepoints_rank_what_removing_a_thing_would_cut() {
    let mut s = session();
    let c = ask(&mut s, "chokepoints");
    let names: Vec<&str> = c.cols.iter().map(|c| c.name).collect();
    assert_eq!(names, ["id", "name", "type", "access lost", "identities"]);
    assert_eq!(
        choke_rows(&c),
        [
            ("deploy".into(), 3, 1),
            ("eng".into(), 2, 2),
            ("vault".into(), 2, 2)
        ]
    );
    // Only access to the database; only groups; an earlier day with the temporary admin grant.
    assert_eq!(
        choke_rows(&ask(&mut s, "chokepoints to db")),
        [("vault".into(), 2, 2), ("deploy".into(), 1, 1)]
    );
    assert_eq!(
        choke_rows(&ask(&mut s, "chokepoints group")),
        [("eng".into(), 2, 2)]
    );
    assert_eq!(
        choke_rows(&ask(&mut s, "chokepoints at 2026-11-17 limit 1")),
        [("admin".into(), 4, 2)]
    );
    assert!(parse("chokepoints to").unwrap_err().contains("'to' needs"));
    assert!(parse("chokepoints group extra").is_err());
}

#[test]
fn chokepoints_agree_with_removing_every_thing() {
    let dir = std::env::temp_dir().join(format!("ambitdb-choke-{}", std::process::id()));
    ambitdb::generate::generate(&dir, 60, 3).unwrap();
    let rules_path = dir.join("rules.toml");
    let mut s = Session::open(&dir, Some(&rules_path)).unwrap();
    let g = load_dir(&dir).unwrap();
    let rules = ambitdb::rules::load_rules(&rules_path, &g).unwrap();
    let starts = ambitdb::batch::starting_points(&g, &rules);
    let mut ends = ambitdb::batch::Ends::default();
    let reach = |ends: &mut ambitdb::batch::Ends, src: u32| -> std::collections::HashSet<u32> {
        ends.compute(&g, &rules, src, None)
            .map(|(e, _)| e)
            .collect()
    };
    let before: Vec<_> = starts.iter().map(|&src| reach(&mut ends, src)).collect();

    // Remove each thing in turn and count, for every identity, what it no longer reaches.
    let mut expect: Vec<(String, i64, i64)> = Vec::new();
    for v in 0..g.node_count() as u32 {
        ends.block(Some(v));
        let (mut cut, mut who) = (0i64, 0i64);
        for (i, &src) in starts.iter().enumerate() {
            if src == v {
                continue;
            }
            let after = reach(&mut ends, src);
            let lost = before[i]
                .iter()
                .filter(|&&e| e != v && !after.contains(&e))
                .count();
            if lost > 0 {
                cut += lost as i64;
                who += 1;
            }
        }
        if cut > 0 {
            expect.push((g.key(v).to_string(), cut, who));
        }
    }
    ends.block(None);
    expect.sort_by(|a, b| (b.1, b.2).cmp(&(a.1, a.2)).then(a.0.cmp(&b.0)));

    let got = choke_rows(&ask(&mut s, "chokepoints limit 15"));
    assert_eq!(got, expect[..15.min(expect.len())]);
    assert!(
        got.len() >= 10,
        "a generated company has chokepoints: {got:?}"
    );
}

/// (from, kind, to, last used, access lost, identities) rows of an unused answer.
fn unused_rows(c: &Collect) -> Vec<(String, String, String, String, i64, i64)> {
    c.rows
        .iter()
        .map(|r| match (&r[7], &r[8]) {
            (Value::Int(n), Value::Int(w)) => (
                r[0].display(),
                r[2].display(),
                r[3].display(),
                r[5].display(),
                *n,
                *w,
            ),
            other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn unused_ranks_idle_connections_by_the_access_they_give() {
    let mut s = session();
    let c = ask(&mut s, "unused days 20 at 2026-12-01");
    let names: Vec<&str> = c.cols.iter().map(|c| c.name).collect();
    assert_eq!(
        names,
        [
            "from",
            "from name",
            "kind",
            "to",
            "to name",
            "last used",
            "idle days",
            "access lost",
            "identities"
        ]
    );
    let row = |f: &str, k: &str, t: &str, last: &str, n: i64, w: i64| {
        (f.into(), k.into(), t.into(), last.into(), n, w)
    };
    assert_eq!(
        unused_rows(&c),
        [
            row("eng", "pushes code", "repo", "2026-09-01", 3, 3),
            row("admin", "manages", "bucket", "2026-11-05", 1, 1),
            row("admin", "reads and writes", "db", "never", 1, 1),
        ]
    );
    // Idle days are counted from the given day; never-used connections have none.
    assert_eq!(c.rows[0][6], Value::Int(91));
    assert_eq!(c.rows[2][6], Value::Null);

    // A longer window leaves the oldest and the never used; a kind, and a target, narrow it down.
    assert_eq!(
        unused_rows(&ask(&mut s, "unused at 2026-12-01")),
        [
            row("eng", "pushes code", "repo", "2026-09-01", 3, 3),
            row("admin", "reads and writes", "db", "never", 1, 1)
        ]
    );
    assert_eq!(
        unused_rows(&ask(&mut s, "unused manages days 20 at 2026-12-01")),
        [row("admin", "manages", "bucket", "2026-11-05", 1, 1)]
    );
    assert_eq!(
        unused_rows(&ask(&mut s, "unused at 2026-12-01 days 20 to db")),
        [row("admin", "reads and writes", "db", "never", 1, 1)]
    );
    // While the temporary admin grant was alive, the admin role carried more access.
    assert_eq!(
        unused_rows(&ask(&mut s, "unused \"reads and writes\" at 2026-11-17")),
        [row("admin", "reads and writes", "db", "never", 3, 3)]
    );

    assert!(parse("unused days soon")
        .unwrap_err()
        .contains("whole number"));
    let mut c = Collect::default();
    let err = s.execute("unused nothing", &mut c).unwrap_err();
    assert!(err.contains("kind 'nothing' not found"), "{err}");
}

#[test]
fn unused_needs_last_used_dates() {
    let dir = std::env::temp_dir().join(format!("ambitdb-nolast-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("nodes.csv"), "id,type\na,key\nb,role\n").unwrap();
    std::fs::write(dir.join("edges.csv"), "from,to,kind\na,b,uses\n").unwrap();
    let mut s = Session::open(&dir, None).unwrap();
    let mut c = Collect::default();
    let err = s.execute("unused", &mut c).unwrap_err();
    assert!(err.contains("no connection has a last_used date"), "{err}");
}

#[test]
fn unused_agrees_with_removing_every_idle_connection() {
    let dir = std::env::temp_dir().join(format!("ambitdb-unused-{}", std::process::id()));
    ambitdb::generate::generate(&dir, 80, 9).unwrap();
    let rules_path = dir.join("rules.toml");
    let mut s = Session::open(&dir, Some(&rules_path)).unwrap();
    let g = load_dir(&dir).unwrap();
    let rules = ambitdb::rules::load_rules(&rules_path, &g).unwrap();
    let starts = ambitdb::batch::starting_points(&g, &rules);
    let day = parse_date("2026-12-01").unwrap();
    let last_used = g.attrs.get("last_used").unwrap();

    // Alive connections last used more than 30 days before the day, or never.
    let idle: Vec<u32> = (0..g.edge_count() as u32)
        .filter(|&e| ambitdb::walk::alive(&g, e, Some(day)))
        .filter(|&e| match g.edge_attr(e, last_used) {
            None | Some("") => false,
            Some("never") => true,
            Some(d) => parse_date(d).unwrap() < day - 30,
        })
        .collect();
    assert!(idle.len() > 20, "the generator marks idle connections");

    let mut ends = ambitdb::batch::Ends::default();
    let reach = |ends: &mut ambitdb::batch::Ends, src: u32| -> std::collections::HashSet<u32> {
        ends.compute(&g, &rules, src, Some(day))
            .map(|(e, _)| e)
            .collect()
    };
    let before: Vec<_> = starts.iter().map(|&src| reach(&mut ends, src)).collect();
    let mut expect: Vec<(String, String, String, i64, i64)> = Vec::new();
    for &e in &idle {
        ends.block_edge(Some(e));
        let (mut cut, mut who) = (0i64, 0i64);
        for (i, &src) in starts.iter().enumerate() {
            let lost = before[i].len() - reach(&mut ends, src).len();
            if lost > 0 {
                cut += lost as i64;
                who += 1;
            }
        }
        if cut > 0 {
            let k = |n: u32| g.key(n).to_string();
            expect.push((
                k(g.edge_from(e)),
                g.kind_name(e).to_string(),
                k(g.edge_to(e)),
                cut,
                who,
            ));
        }
    }
    ends.block_edge(None);
    expect.sort_by(|a, b| {
        (b.3, b.4)
            .cmp(&(a.3, a.4))
            .then((&a.0, &a.2, &a.1).cmp(&(&b.0, &b.2, &b.1)))
    });

    let got: Vec<(String, String, String, i64, i64)> =
        unused_rows(&ask(&mut s, "unused days 30 at 2026-12-01 limit 15"))
            .into_iter()
            .map(|(f, k, t, _, n, w)| (f, k, t, n, w))
            .collect();
    assert_eq!(got, expect[..15.min(expect.len())]);
    assert!(got.len() >= 10, "{got:?}");
}
