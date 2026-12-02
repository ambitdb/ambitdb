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
