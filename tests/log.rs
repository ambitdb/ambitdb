//! Checks the change log: sync, apply, replay on open, compact, and the safety rules.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use ambitdb::format;
use ambitdb::graph::{load_dir, open, Graph, NodeId};
use ambitdb::log::{commit, log_path, read_change_file, sync_changes, Change, Lock};
use ambitdb::rules::any_path;
use ambitdb::time::{parse_date, NEVER_END};
use ambitdb::walk::{render_path, Walker};

fn day(s: &str) -> i32 {
    parse_date(s).unwrap()
}

/// A fresh folder holding a `.ambit` file imported from the example company.
fn fresh(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("ambitdb-log-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/company");
    let db = dir.join("co.ambit");
    format::write(&load_dir(&src).unwrap(), &db).unwrap();
    (dir, db)
}

/// A folder with today's state: `nodes` and `edges` rows after the headers.
fn state(dir: &Path, nodes: &str, edges: &str) -> PathBuf {
    let s = dir.join("today");
    std::fs::create_dir_all(&s).unwrap();
    std::fs::write(s.join("nodes.csv"), format!("id,type,name\n{nodes}")).unwrap();
    std::fs::write(s.join("edges.csv"), format!("from,to,kind\n{edges}")).unwrap();
    s
}

/// The example company as seen on Dec 5: a new key, and the build server connection gone.
const DEC5_NODES: &str = "key,key,CI deploy key\ndev,person,Developer\ncon,person,Contractor\ndeploy,role,Deploy role\nadmin,role,Admin role\neng,group,Engineering group\nbuild,server,Build server\nvault,vault,Secrets vault\ndb,database,Customer database\nbucket,bucket,Backup bucket\nrepo,repo,Source code\nk2,key,Backup key\n";
const DEC5_EDGES: &str = "key,deploy,uses\ndeploy,vault,reads secrets\nvault,db,holds password\nadmin,db,reads and writes\nadmin,bucket,manages\ndev,eng,member of\ncon,eng,member of\neng,repo,pushes code\nk2,deploy,uses\n";

fn sync(db: &Path, today: &Path, on: &str) -> Vec<Change> {
    let _lock = Lock::take(db).unwrap();
    let mut g = open(db).unwrap();
    let changes = sync_changes(&g, &load_dir(today).unwrap(), day(on)).unwrap();
    commit(db, &mut g, &changes).unwrap();
    changes
}

/// Every thing, connection and any-path walk on several days, as text.
fn fingerprint(g: &Graph) -> String {
    let mut out = String::new();
    for n in 0..g.node_count() as NodeId {
        out += &format!("{} {} {}\n", g.key(n), g.name(n), g.type_name(n));
    }
    let mut edges: Vec<String> = (0..g.edge_count() as u32)
        .map(|e| {
            format!(
                "{} {} {} {} {}",
                g.key(g.edge_from(e)),
                g.key(g.edge_to(e)),
                g.kind_name(e),
                g.edge_start(e),
                g.edge_end(e)
            )
        })
        .collect();
    edges.sort();
    out += &edges.join("\n");
    let rule = any_path(g);
    let mut w = Walker::new();
    for src in 0..g.node_count() as NodeId {
        for at in [
            None,
            Some(day("2026-11-20")),
            Some(day("2026-12-04")),
            Some(day("2026-12-05")),
        ] {
            for f in w.run(g, &rule, src, at, true) {
                out += &format!("\n{at:?} {}", render_path(g, src, f.path.as_ref().unwrap()));
            }
        }
    }
    out
}

fn reach(g: &Graph, from: &str, at: Option<i32>) -> Vec<String> {
    let rule = any_path(g);
    let mut v: Vec<String> = Walker::new()
        .run(g, &rule, g.find(from).unwrap(), at, false)
        .iter()
        .map(|f| g.name(f.node).to_string())
        .collect();
    v.sort();
    v
}

#[test]
fn sync_records_what_changed() {
    let (dir, db) = fresh("sync");
    let today = state(&dir, DEC5_NODES, DEC5_EDGES);
    let changes = sync(&db, &today, "2026-12-05");
    let mut kinds: Vec<String> = changes
        .iter()
        .map(|c| match c {
            Change::Add { id, .. } => format!("add {id}"),
            Change::Connect { from, to, .. } => format!("connect {from}-{to}"),
            Change::Disconnect {
                from, to, day: d, ..
            } => format!("disconnect {from}-{to} {d}"),
        })
        .collect();
    kinds.sort();
    assert_eq!(
        kinds,
        [
            "add k2",
            "connect k2-deploy",
            &format!("disconnect deploy-build {}", day("2026-12-05"))
        ]
    );

    // Reopening replays the log: history before Dec 5 is unchanged, the new state after it.
    let g = open(&db).unwrap();
    assert_eq!(g.pending_changes(), 3);
    assert!(reach(&g, "key", Some(day("2026-12-04"))).contains(&"Build server".to_string()));
    assert!(!reach(&g, "key", None).contains(&"Build server".to_string()));
    assert_eq!(
        reach(&g, "Backup key", None),
        ["Customer database", "Deploy role", "Secrets vault"]
    );
    assert!(reach(&g, "Backup key", Some(day("2026-12-04"))).is_empty());
}

#[test]
fn syncing_the_same_state_again_changes_nothing() {
    let (dir, db) = fresh("again");
    let today = state(&dir, DEC5_NODES, DEC5_EDGES);
    sync(&db, &today, "2026-12-05");
    assert!(sync(&db, &today, "2026-12-06").is_empty());
}

#[test]
fn ended_rows_in_a_sync_folder_do_not_count() {
    let (dir, db) = fresh("ended-rows");
    let today = dir.join("today");
    std::fs::create_dir_all(&today).unwrap();
    std::fs::write(
        today.join("nodes.csv"),
        format!("id,type,name\n{DEC5_NODES}"),
    )
    .unwrap();
    std::fs::write(
        today.join("edges.csv"),
        format!(
            "from,to,kind,start,end\neng,admin,temporary admin,2026-11-10,2026-11-24\n{}",
            DEC5_EDGES.replace('\n', ",,\n")
        ),
    )
    .unwrap();
    let changes = sync(&db, &today, "2026-12-05");
    assert!(!changes
        .iter()
        .any(|c| matches!(c, Change::Connect { kind, .. } if kind == "temporary admin")));
}

#[test]
fn compact_keeps_every_answer_and_removes_the_log() {
    let (dir, db) = fresh("compact");
    let today = state(&dir, DEC5_NODES, DEC5_EDGES);
    sync(&db, &today, "2026-12-05");
    let before = fingerprint(&open(&db).unwrap());

    {
        let _lock = Lock::take(&db).unwrap();
        let g = open(&db).unwrap();
        format::write(&g.compacted(), &db).unwrap();
        ambitdb::log::remove(&db).unwrap();
    }
    assert!(!log_path(&db).exists());
    let g = open(&db).unwrap();
    assert_eq!(g.pending_changes(), 0);
    assert_eq!(fingerprint(&g), before);
}

#[test]
fn an_old_log_is_ignored_after_compact() {
    let (dir, db) = fresh("stale");
    let today = state(&dir, DEC5_NODES, DEC5_EDGES);
    sync(&db, &today, "2026-12-05");
    let old_log = std::fs::read(log_path(&db)).unwrap();
    let g = open(&db).unwrap();
    format::write(&g.compacted(), &db).unwrap();
    // A crash between writing the new file and removing the log leaves the old log behind.
    std::fs::write(log_path(&db), old_log).unwrap();
    let g = open(&db).unwrap();
    assert_eq!(g.pending_changes(), 0);
    assert!(g.log_warning().unwrap().contains("already compacted"));
    assert_eq!(reach(&g, "Backup key", None).len(), 3);
}

#[test]
fn a_bad_batch_writes_nothing() {
    let (dir, db) = fresh("bad-batch");
    let file = dir.join("changes.csv");
    std::fs::write(
        &file,
        "op,id,type,from,to,kind,day\nadd,k9,key,,,,\nconnect,,,k9,nobody,uses,2026-12-05\n",
    )
    .unwrap();
    let mut g = open(&db).unwrap();
    let changes = read_change_file(&file, day("2026-12-05")).unwrap();
    let err = commit(&db, &mut g, &changes).unwrap_err();
    assert!(err.contains("change 2") && err.contains("nobody"), "{err}");
    assert!(!log_path(&db).exists());
}

#[test]
fn apply_adds_and_ends_and_reconnects() {
    let (dir, db) = fresh("apply");
    let file = dir.join("changes.csv");
    std::fs::write(
        &file,
        "op,id,type,name,from,to,kind,day,vendor\n\
         add,k9,key,Spare key,,,,,aws\n\
         connect,,,,k9,admin,uses,2026-12-01,\n\
         disconnect,,,,k9,admin,uses,2026-12-03,\n\
         connect,,,,k9,admin,uses,2026-12-10,\n",
    )
    .unwrap();
    let mut g = open(&db).unwrap();
    commit(&db, &mut g, &read_change_file(&file, 0).unwrap()).unwrap();

    let g = open(&db).unwrap();
    let k9 = g.find("Spare key").unwrap();
    assert_eq!(g.node_attr(k9, g.attrs.get("vendor").unwrap()), Some("aws"));
    assert!(reach(&g, "k9", Some(day("2026-12-02"))).contains(&"Admin role".to_string()));
    assert!(reach(&g, "k9", Some(day("2026-12-05"))).is_empty());
    assert!(reach(&g, "k9", None).contains(&"Admin role".to_string()));
}

#[test]
fn a_cut_short_record_is_ignored_with_a_warning() {
    let (dir, db) = fresh("torn");
    let today = state(&dir, DEC5_NODES, DEC5_EDGES);
    sync(&db, &today, "2026-12-05");
    let mut f = OpenOptions::new().append(true).open(log_path(&db)).unwrap();
    f.write_all(&[40, 0, 0, 0, 1, 2, 3, 4, 2, 9]).unwrap();
    drop(f);
    let g = open(&db).unwrap();
    assert_eq!(g.pending_changes(), 3);
    assert!(g.log_warning().unwrap().contains("incomplete write"));
}

#[test]
fn one_writer_at_a_time() {
    let (_, db) = fresh("lock");
    let first = Lock::take(&db).unwrap();
    assert!(Lock::take(&db).unwrap_err().contains("another ambitdb"));
    drop(first);
    assert!(Lock::take(&db).is_ok());
}

#[test]
fn sync_days_must_move_forward() {
    let (dir, db) = fresh("backward");
    let today = state(&dir, DEC5_NODES, DEC5_EDGES);
    sync(&db, &today, "2026-12-05");
    // Everything started on Dec 5 or earlier ends on Dec 5 here, including k2's connection that
    // only started that day, which is refused.
    let empty = state(&dir.join("empty"), DEC5_NODES, "");
    let g = open(&db).unwrap();
    let err = sync_changes(&g, &load_dir(&empty).unwrap(), day("2026-12-05")).unwrap_err();
    assert!(err.contains("move forward"), "{err}");
}

#[test]
fn connect_refuses_a_duplicate_open_connection() {
    let (_, db) = fresh("dup");
    let mut g = open(&db).unwrap();
    let c = Change::Connect {
        from: "key".into(),
        to: "deploy".into(),
        kind: "uses".into(),
        start: day("2026-12-05"),
        end: NEVER_END,
        attrs: vec![],
    };
    assert!(commit(&db, &mut g, &[c])
        .unwrap_err()
        .contains("already has an open"));
}
