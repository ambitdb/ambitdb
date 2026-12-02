//! The network server, tested over a real TCP connection with raw protocol bytes, so it is held
//! to docs/PROTOCOL.md and not only to itself.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use ambitdb::query::{Collect, Session, Value};
use ambitdb::wire::{self, Body, Fields};

fn company() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/company")
}

/// A server on a free port. Stopped when dropped.
struct Server {
    child: Child,
    addr: String,
}

impl Server {
    fn start(db: &Path) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ambitdb"))
            .arg("serve")
            .arg(db)
            .args(["--listen", "127.0.0.1:0"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        log.read_line(&mut line).unwrap();
        // Keep reading the log, as a terminal would.
        std::thread::spawn(move || std::io::copy(&mut log, &mut std::io::sink()));
        let addr = line
            .split_whitespace()
            .find(|w| w.starts_with("127.0.0.1:"))
            .unwrap_or_else(|| panic!("no address in: {line}"))
            .trim_end_matches(':')
            .to_string();
        Server { child, addr }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A minimal client, written straight from the protocol document.
struct Client {
    s: TcpStream,
    next_id: u32,
}

#[derive(Debug, PartialEq)]
enum Answer {
    Table {
        cols: Vec<(String, u8)>,
        rows: Vec<Vec<Value>>,
        done_rows: u64,
        note: Option<String>,
    },
    Error {
        code: String,
        message: String,
    },
}

impl Client {
    fn connect(addr: &str) -> (Client, Vec<u8>) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(b"AMBT\x00\x01\x00\x00").unwrap();
        let mut hello = Body::default();
        hello.str("test-client 0").str("none").str("");
        wire::write_message(&mut s, wire::HELLO, &hello.0).unwrap();
        let (ty, body) = wire::read_message(&mut s, wire::MAX_SERVER_MESSAGE).unwrap();
        assert_eq!(ty, wire::WELCOME, "expected Welcome");
        (Client { s, next_id: 1 }, body)
    }

    fn send_query(&mut self, text: &str, params: &[&str]) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        let mut b = Body::default();
        b.u32(id).str(text).u16(params.len() as u16);
        for p in params {
            b.str(p);
        }
        wire::write_message(&mut self.s, wire::QUERY, &b.0).unwrap();
        id
    }

    fn read_answer(&mut self, id: u32, notices: &mut Vec<String>) -> Answer {
        let (mut cols, mut rows) = (Vec::new(), Vec::new());
        loop {
            let (ty, body) = wire::read_message(&mut self.s, wire::MAX_SERVER_MESSAGE).unwrap();
            let mut f = Fields::new(&body);
            match ty {
                wire::NOTICE => notices.push(f.str().unwrap()),
                wire::COLUMNS => {
                    assert_eq!(f.u32().unwrap(), id);
                    for _ in 0..f.u16().unwrap() {
                        cols.push((f.str().unwrap(), f.u8().unwrap()));
                    }
                }
                wire::ROWS => {
                    assert_eq!(f.u32().unwrap(), id);
                    for _ in 0..f.u32().unwrap() {
                        rows.push((0..cols.len()).map(|_| f.value().unwrap()).collect());
                    }
                }
                wire::DONE => {
                    assert_eq!(f.u32().unwrap(), id);
                    let done_rows = f.u64().unwrap();
                    let note = f.opt_str().unwrap();
                    assert!(f.f64().unwrap() >= 0.0);
                    return Answer::Table {
                        cols,
                        rows,
                        done_rows,
                        note,
                    };
                }
                wire::ERROR => {
                    assert_eq!(f.u32().unwrap(), id);
                    return Answer::Error {
                        code: f.str().unwrap(),
                        message: f.str().unwrap(),
                    };
                }
                other => panic!("unexpected message {}", other as char),
            }
        }
    }

    fn ask(&mut self, text: &str, params: &[&str]) -> Answer {
        let id = self.send_query(text, params);
        self.read_answer(id, &mut Vec::new())
    }
}

fn expected(db: &Path, text: &str) -> Collect {
    let mut s = Session::open(db, None).unwrap();
    let mut c = Collect::default();
    s.execute(text, &mut c).unwrap();
    c
}

#[test]
fn answers_match_the_engine() {
    let server = Server::start(&company());
    let (mut c, welcome) = Client::connect(&server.addr);

    let mut w = Fields::new(&welcome);
    assert_eq!(w.u16().unwrap(), 0);
    assert!(w.str().unwrap().starts_with("ambitdb "));
    let g = ambitdb::graph::load_dir(&company()).unwrap();
    assert_eq!(w.u64().unwrap(), g.node_count() as u64);
    assert_eq!(w.u64().unwrap(), g.edge_count() as u64);

    for q in [
        "reach from key",
        "reach from key at 2026-11-10 why",
        "paths from key to db",
        "stats",
    ] {
        let want = expected(&company(), q);
        match c.ask(q, &[]) {
            Answer::Table {
                cols,
                rows,
                done_rows,
                ..
            } => {
                let names: Vec<&str> = cols.iter().map(|(n, _)| n.as_str()).collect();
                let want_names: Vec<&str> = want.cols.iter().map(|c| c.name).collect();
                assert_eq!(names, want_names, "{q}");
                assert_eq!(rows, want.rows, "{q}");
                assert_eq!(done_rows, want.rows.len() as u64, "{q}");
            }
            e => panic!("{q}: {e:?}"),
        }
    }
}

#[test]
fn parameters_are_names_never_query_words() {
    let server = Server::start(&company());
    let (mut c, _) = Client::connect(&server.addr);
    let want = expected(&company(), r#"reach from "CI deploy key" at 2026-11-10"#);
    match c.ask("reach from $1 at $2", &["CI deploy key", "2026-11-10"]) {
        Answer::Table { rows, .. } => assert_eq!(rows, want.rows),
        e => panic!("{e:?}"),
    }
    // A parameter that tries to add query words is one (unknown) name.
    match c.ask("reach from $1", &["key at 2026-01-01 why"]) {
        Answer::Error { code, .. } => assert_eq!(code, "not_found"),
        e => panic!("{e:?}"),
    }
}

#[test]
fn bad_queries_are_errors_and_the_connection_stays_open() {
    let server = Server::start(&company());
    let (mut c, _) = Client::connect(&server.addr);
    assert!(
        matches!(c.ask("fly to the moon", &[]), Answer::Error { code, .. } if code == "syntax")
    );
    assert!(
        matches!(c.ask("reach from nobody", &[]), Answer::Error { code, .. } if code == "not_found")
    );
    assert!(
        matches!(c.ask("use rules \"/etc/passwd\"", &[]), Answer::Error { code, .. } if code == "invalid")
    );
    assert!(matches!(c.ask("reach from $1", &[]), Answer::Error { code, .. } if code == "syntax"));
    // Still answering after all of that.
    assert!(matches!(c.ask("stats", &[]), Answer::Table { .. }));
}

#[test]
fn pipelined_queries_ping_and_unknown_messages() {
    let server = Server::start(&company());
    let (mut c, _) = Client::connect(&server.addr);
    // A message type from some future version is skipped.
    wire::write_message(&mut c.s, b'Z', b"whatever").unwrap();
    let a = c.send_query("reach from key", &[]);
    wire::write_message(&mut c.s, wire::PING, &42u64.to_be_bytes()).unwrap();
    let b = c.send_query("stats", &[]);
    assert!(matches!(
        c.read_answer(a, &mut vec![]),
        Answer::Table { .. }
    ));
    let (ty, body) = wire::read_message(&mut c.s, 1024).unwrap();
    assert_eq!((ty, Fields::new(&body).u64().unwrap()), (wire::PONG, 42));
    assert!(matches!(
        c.read_answer(b, &mut vec![]),
        Answer::Table { .. }
    ));
    wire::write_message(&mut c.s, wire::TERMINATE, &[]).unwrap();
    let mut rest = Vec::new();
    c.s.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty(), "server closes after Terminate");
}

#[test]
fn wrong_clients_are_turned_away() {
    let server = Server::start(&company());

    // Not AmbitDB at all: closed without a word.
    let mut s = TcpStream::connect(&server.addr).unwrap();
    s.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    let mut rest = Vec::new();
    s.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());

    // A major version the server does not speak: one Error, code "version".
    let mut s = TcpStream::connect(&server.addr).unwrap();
    s.write_all(b"AMBT\x00\x09\x00\x00").unwrap();
    let (ty, body) = wire::read_message(&mut s, 4096).unwrap();
    let mut f = Fields::new(&body);
    assert_eq!(
        (ty, f.u32().unwrap(), f.str().unwrap()),
        (wire::ERROR, 0, "version".to_string())
    );

    // An unknown authentication method: one Error, code "auth".
    let mut s = TcpStream::connect(&server.addr).unwrap();
    s.write_all(b"AMBT\x00\x01\x00\x00").unwrap();
    let mut hello = Body::default();
    hello.str("x").str("password").str("secret");
    wire::write_message(&mut s, wire::HELLO, &hello.0).unwrap();
    let (ty, body) = wire::read_message(&mut s, 4096).unwrap();
    let mut f = Fields::new(&body);
    assert_eq!(
        (ty, f.u32().unwrap(), f.str().unwrap()),
        (wire::ERROR, 0, "auth".to_string())
    );
}

#[test]
fn reload_reaches_every_connection() {
    let dir = std::env::temp_dir().join(format!("ambitdb-server-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("co.ambit");
    ambitdb::format::write(&ambitdb::graph::load_dir(&company()).unwrap(), &db).unwrap();

    let server = Server::start(&db);
    let (mut a, _) = Client::connect(&server.addr);
    let (mut b, _) = Client::connect(&server.addr);
    let before = match b.ask("stats", &[]) {
        Answer::Table { rows, .. } => rows,
        e => panic!("{e:?}"),
    };

    // Replace the file with a smaller one, then reload from connection a.
    let mut csv = dir.join("csv");
    std::fs::create_dir_all(&csv).unwrap();
    std::fs::write(csv.join("nodes.csv"), "id,type\nx,key\ny,role\n").unwrap();
    std::fs::write(csv.join("edges.csv"), "from,to,kind\nx,y,uses\n").unwrap();
    ambitdb::format::write(&ambitdb::graph::load_dir(&csv).unwrap(), &db).unwrap();
    match a.ask("reload", &[]) {
        Answer::Table { note, .. } => {
            assert_eq!(
                note.as_deref(),
                Some("reloaded co: 2 things, 1 connections")
            )
        }
        e => panic!("{e:?}"),
    }

    // b learns about it at its next query, with a Notice first.
    let id = b.send_query("stats", &[]);
    let mut notices = Vec::new();
    let after = match b.read_answer(id, &mut notices) {
        Answer::Table { rows, .. } => rows,
        e => panic!("{e:?}"),
    };
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_ne!(before, after);
    csv.pop();
    let _ = std::fs::remove_dir_all(&dir);
}
