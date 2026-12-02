//! A `.ambit` file must give exactly the same answers as the CSV it was imported from, and must
//! refuse files that are damaged or not AmbitDB files.

use std::path::{Path, PathBuf};

use ambitdb::format;
use ambitdb::graph::{load_dir, open, Graph, NodeId};
use ambitdb::rules::{any_path, load_rules};
use ambitdb::walk::{render_path, Walker};

fn company_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/company")
}

/// A fresh temporary path for one test.
fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ambitdb-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn imported(name: &str) -> (Graph, PathBuf) {
    let csv = load_dir(&company_dir()).unwrap();
    let path = temp(name);
    format::write(&csv, &path).unwrap();
    (csv, path)
}

/// Everything a query can observe about a graph, as text.
fn fingerprint(g: &Graph) -> String {
    let mut out = format!(
        "{} {} {}\n",
        g.node_count(),
        g.edge_count(),
        g.skipped_edges
    );
    for n in 0..g.node_count() as NodeId {
        out += &format!(
            "{} {} {} {:?}\n",
            g.key(n),
            g.name(n),
            g.type_name(n),
            g.attrs.get("exposure").and_then(|a| g.node_attr(n, a))
        );
    }
    for e in 0..g.edge_count() as u32 {
        out += &format!(
            "{} {} {} {} {}\n",
            g.key(g.edge_from(e)),
            g.key(g.edge_to(e)),
            g.kind_name(e),
            g.edge_start(e),
            g.edge_end(e)
        );
    }
    let rules = load_rules(&company_dir().join("rules.toml"), g).unwrap();
    let mut walker = Walker::new();
    for rule in rules.iter().chain([any_path(g)].iter()) {
        for src in 0..g.node_count() as NodeId {
            for at in [None, Some(20_403), Some(20_409)] {
                for f in walker.run(g, rule, src, at, true) {
                    out += &format!(
                        "{} {at:?} {}\n",
                        rule.name,
                        render_path(g, src, f.path.as_ref().unwrap())
                    );
                }
            }
        }
    }
    out
}

#[test]
fn file_gives_the_same_answers_as_csv() {
    let (csv, path) = imported("same.ambit");
    let file = open(&path).unwrap();
    assert_eq!(fingerprint(&csv), fingerprint(&file));
}

#[test]
fn find_by_id_and_name_after_opening() {
    let (_, path) = imported("find.ambit");
    let g = open(&path).unwrap();
    for (query, key) in [
        ("key", "key"),
        ("CI deploy key", "key"),
        ("repo", "repo"),
        ("Customer database", "db"),
    ] {
        assert_eq!(g.key(g.find(query).unwrap()), key);
    }
    assert!(g.find("nobody").is_err());
}

#[test]
fn rewriting_an_opened_file_is_identical() {
    let (_, path) = imported("first.ambit");
    let again = temp("second.ambit");
    format::write(&open(&path).unwrap(), &again).unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        std::fs::read(&again).unwrap()
    );
}

#[test]
fn refuses_files_that_are_not_ambitdb() {
    let path = temp("not.ambit");
    std::fs::write(&path, b"id,type\nkey,key\n").unwrap();
    let err = open(&path).err().unwrap();
    assert!(err.contains("not a AmbitDB file"), "{err}");
}

#[test]
fn refuses_a_cut_short_file() {
    let (_, path) = imported("short.ambit");
    let bytes = std::fs::read(&path).unwrap();
    for keep in [50, 300, bytes.len() / 2, bytes.len() - 70] {
        let cut = temp("cut.ambit");
        std::fs::write(&cut, &bytes[..keep]).unwrap();
        assert!(
            open(&cut).is_err(),
            "a file cut to {keep} bytes was accepted"
        );
    }
}

#[test]
fn refuses_another_version() {
    let (_, path) = imported("version.ambit");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[4..8].copy_from_slice(&99u32.to_le_bytes());
    let other = temp("v99.ambit");
    std::fs::write(&other, bytes).unwrap();
    let err = open(&other).err().unwrap();
    assert!(err.contains("version 99"), "{err}");
}
