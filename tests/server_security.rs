//! The network server's protocol 1.1 features over real connections: tokens, TLS and named
//! databases, plus the rule that a network address needs both TLS and users.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use ambitdb::query::Value;
use ambitdb::wire::{self, Body, Fields};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ambitdb"))
}

/// A fresh folder for one test.
fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ambitdb-sec-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// A folder holding the example company twice, as the databases `acme` and `globex`.
fn two_databases(dir: &Path) -> PathBuf {
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let company = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/company");
    for name in ["acme", "globex"] {
        run(bin()
            .arg("import")
            .arg(&company)
            .arg("--out")
            .arg(data.join(format!("{name}.ambit"))));
    }
    data
}

fn add_user(users: &Path, name: &str, dbs: &[&str]) -> String {
    let mut cmd = bin();
    cmd.args(["user", "add"]).arg(users).args(["--name", name]);
    for d in dbs {
        cmd.args(["--database", d]);
    }
    run(&mut cmd).trim().to_string()
}

/// A server on a free port. Stopped when dropped.
struct Server {
    child: Child,
    addr: String,
    banner: String,
}

impl Server {
    fn start(data: &Path, extra: &[&str]) -> Server {
        let mut child = bin()
            .arg("serve")
            .arg(data)
            .args(["--listen", "127.0.0.1:0"])
            .args(extra)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut log = BufReader::new(child.stderr.take().unwrap());
        let mut banner = String::new();
        log.read_line(&mut banner).unwrap();
        std::thread::spawn(move || std::io::copy(&mut log, &mut std::io::sink()));
        let addr = banner
            .split_whitespace()
            .find(|w| w.starts_with("127.0.0.1:"))
            .unwrap_or_else(|| panic!("no address in: {banner}"))
            .trim_end_matches(':')
            .to_string();
        Server {
            child,
            addr,
            banner,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

/// What a server said to Hello.
#[derive(Debug)]
enum Reply {
    Welcome {
        minor: u16,
        things: u64,
        database: Option<String>,
        user: Option<String>,
    },
    Error {
        code: String,
        message: String,
    },
}

/// The opening bytes and a Hello. `database: None` sends a 1.0 Hello, without the field.
fn hello(s: &mut dyn Stream, auth: &str, token: &str, database: Option<&str>) -> Reply {
    let minor: u16 = if database.is_some() { 1 } else { 0 };
    s.write_all(b"AMBT\x00\x01").unwrap();
    s.write_all(&minor.to_be_bytes()).unwrap();
    let mut b = Body::default();
    b.str("security-test 0").str(auth).str(token);
    if let Some(d) = database {
        b.str(d);
    }
    wire::write_message(&mut &mut *s, wire::HELLO, &b.0).unwrap();
    s.flush().unwrap();
    let (ty, body) = wire::read_message(&mut &mut *s, wire::MAX_SERVER_MESSAGE).unwrap();
    let mut f = Fields::new(&body);
    match ty {
        wire::WELCOME => {
            let minor = f.u16().unwrap();
            let _server = f.str().unwrap();
            let things = f.u64().unwrap();
            let _connections = f.u64().unwrap();
            let _rules = f.opt_str().unwrap();
            let _warning = f.opt_str().unwrap();
            let database = (!f.is_empty()).then(|| f.str().unwrap());
            let user = if f.is_empty() {
                None
            } else {
                f.opt_str().unwrap()
            };
            Reply::Welcome {
                minor,
                things,
                database,
                user,
            }
        }
        wire::ERROR => {
            assert_eq!(f.u32().unwrap(), 0);
            Reply::Error {
                code: f.str().unwrap(),
                message: f.str().unwrap(),
            }
        }
        t => panic!("unexpected message {}", t as char),
    }
}

fn plain(addr: &str) -> TcpStream {
    TcpStream::connect(addr).unwrap()
}

fn tls(addr: &str, cert: &Path) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    let mut roots = rustls::RootCertStore::empty();
    for c in ambitdb::tls::read_certs(cert).unwrap() {
        roots.add(c).unwrap();
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
    rustls::StreamOwned::new(conn, TcpStream::connect(addr).unwrap())
}

/// Runs one query and returns its rows, or the error code.
fn query(s: &mut dyn Stream, text: &str) -> Result<Vec<Vec<Value>>, String> {
    let mut b = Body::default();
    b.u32(1).str(text).u16(0);
    wire::write_message(&mut &mut *s, wire::QUERY, &b.0).unwrap();
    s.flush().unwrap();
    let mut rows = Vec::new();
    let mut ncols = 0;
    loop {
        let (ty, body) = wire::read_message(&mut &mut *s, wire::MAX_SERVER_MESSAGE).unwrap();
        let mut f = Fields::new(&body);
        let _id = f.u32().unwrap();
        match ty {
            wire::COLUMNS => ncols = f.u16().unwrap() as usize,
            wire::ROWS => {
                for _ in 0..f.u32().unwrap() {
                    rows.push((0..ncols).map(|_| f.value().unwrap()).collect());
                }
            }
            wire::DONE => return Ok(rows),
            wire::ERROR => return Err(format!("{}: {}", f.str().unwrap(), f.str().unwrap())),
            wire::NOTICE => {}
            t => panic!("unexpected message {}", t as char),
        }
    }
}

fn error(reply: Reply) -> (String, String) {
    match reply {
        Reply::Error { code, message } => (code, message),
        w => panic!("expected an error, got {w:?}"),
    }
}

#[test]
fn tokens_are_required_and_checked() {
    let dir = tmp("tokens");
    let data = two_databases(&dir);
    let users = dir.join("users.toml");
    let nir = add_user(&users, "nir", &[]);
    let ci = add_user(&users, "ci", &["acme"]);
    let server = Server::start(&data, &["--users", users.to_str().unwrap()]);
    assert!(
        server.banner.contains("2 databases (acme, globex)") && server.banner.contains("2 users"),
        "{}",
        server.banner
    );

    let (code, msg) = error(hello(&mut plain(&server.addr), "none", "", Some("acme")));
    assert_eq!(code, "auth");
    assert!(msg.contains("needs a token"), "{msg}");

    let (code, msg) = error(hello(
        &mut plain(&server.addr),
        "token",
        "ambt_nope",
        Some("acme"),
    ));
    assert_eq!(
        (code.as_str(), msg.as_str()),
        ("auth", "the token is not valid")
    );

    let (code, msg) = error(hello(&mut plain(&server.addr), "token", &nir, Some("")));
    assert_eq!(code, "not_found");
    assert!(msg.contains("choose one of: acme, globex"), "{msg}");

    let mut s = plain(&server.addr);
    match hello(&mut s, "token", &nir, Some("acme")) {
        Reply::Welcome {
            minor,
            things,
            database,
            user,
        } => {
            assert_eq!((minor, things), (1, 11));
            assert_eq!(database.as_deref(), Some("acme"));
            assert_eq!(user.as_deref(), Some("nir"));
        }
        e => panic!("{e:?}"),
    }
    let dbs = query(&mut s, "databases").unwrap();
    assert_eq!(dbs.len(), 2);
    assert_eq!(
        dbs[0],
        vec![
            Value::Text("acme".into()),
            Value::Int(11),
            Value::Int(10),
            Value::Text("yes".into())
        ]
    );
    assert_eq!(dbs[1][3], Value::Text("".into()));
    assert_eq!(query(&mut s, "reach from key").unwrap().len(), 4);

    // `ci` may open acme only, and only sees acme.
    let (code, msg) = error(hello(
        &mut plain(&server.addr),
        "token",
        &ci,
        Some("globex"),
    ));
    assert_eq!(code, "auth");
    assert!(msg.contains("may not open the database 'globex'"), "{msg}");
    let mut s = plain(&server.addr);
    assert!(matches!(
        hello(&mut s, "token", &ci, Some("acme")),
        Reply::Welcome { .. }
    ));
    let dbs = query(&mut s, "databases").unwrap();
    assert_eq!(dbs.len(), 1);
}

#[test]
fn a_server_without_users_refuses_tokens_and_old_clients_still_work() {
    let dir = tmp("no-users");
    let data = two_databases(&dir).join("acme.ambit");
    let server = Server::start(&data, &[]);

    let (code, _) = error(hello(&mut plain(&server.addr), "token", "ambt_x", Some("")));
    assert_eq!(code, "auth");

    // A 1.0 client: no database field in Hello. It gets the only database.
    let mut s = plain(&server.addr);
    match hello(&mut s, "none", "", None) {
        Reply::Welcome {
            minor,
            database,
            user,
            ..
        } => {
            assert_eq!(minor, 0);
            assert_eq!(database.as_deref(), Some("acme")); // sent anyway; a 1.0 client skips it
            assert_eq!(user, None);
        }
        e => panic!("{e:?}"),
    }
    assert_eq!(query(&mut s, "reach from key").unwrap().len(), 4);
}

#[test]
fn databases_are_found_by_name() {
    let dir = tmp("names");
    let data = two_databases(&dir);
    // globex has its own rules; acme uses none.
    std::fs::write(
        data.join("globex.rules.toml"),
        "[[rule]]\nname = \"public-only\"\nstart = { where = { exposure = \"public\" } }\n  [[rule.step]]\n  repeat = { min = 1 }\n",
    )
    .unwrap();
    let server = Server::start(&data, &[]);

    let mut g = plain(&server.addr);
    assert!(matches!(
        hello(&mut g, "none", "", Some("globex")),
        Reply::Welcome { .. }
    ));
    assert_eq!(
        query(&mut g, "reach from key rule public-only")
            .unwrap()
            .len(),
        4
    );
    let mut a = plain(&server.addr);
    assert!(matches!(
        hello(&mut a, "none", "", Some("acme")),
        Reply::Welcome { .. }
    ));
    assert!(query(&mut a, "reach from key rule public-only")
        .unwrap_err()
        .starts_with("not_found"));

    for bad in ["nope", "../data/acme", ".hidden", "acme.ambit"] {
        let (code, _) = error(hello(&mut plain(&server.addr), "none", "", Some(bad)));
        assert_eq!(code, "not_found", "{bad}");
    }

    // A database added after the server started is found by name, without a restart.
    std::fs::copy(data.join("acme.ambit"), data.join("initech.ambit")).unwrap();
    let mut i = plain(&server.addr);
    assert!(matches!(
        hello(&mut i, "none", "", Some("initech")),
        Reply::Welcome { .. }
    ));
    let names: Vec<Value> = query(&mut i, "databases")
        .unwrap()
        .into_iter()
        .map(|r| r[0].clone())
        .collect();
    assert_eq!(
        names,
        ["acme", "globex", "initech"].map(|n| Value::Text(n.into()))
    );
}

#[test]
fn tls_is_required_once_the_server_has_a_certificate() {
    let dir = tmp("tls");
    let data = two_databases(&dir).join("acme.ambit");
    let certs = dir.join("certs");
    run(bin().args(["tls", "self-signed", "--out"]).arg(&certs));
    let (cert, key) = (certs.join("cert.pem"), certs.join("key.pem"));
    let server = Server::start(
        &data,
        &[
            "--tls-cert",
            cert.to_str().unwrap(),
            "--tls-key",
            key.to_str().unwrap(),
        ],
    );
    assert!(server.banner.contains("TLS required"), "{}", server.banner);

    let mut s = tls(&server.addr, &cert);
    assert!(matches!(
        hello(&mut s, "none", "", Some("")),
        Reply::Welcome { .. }
    ));
    assert_eq!(query(&mut s, "reach from key").unwrap().len(), 4);

    let (code, msg) = error(hello(&mut plain(&server.addr), "none", "", Some("")));
    assert_eq!(code, "auth");
    assert!(msg.contains("requires TLS"), "{msg}");
}

#[test]
fn a_tls_client_cannot_talk_to_a_server_without_a_certificate() {
    let dir = tmp("tls-none");
    let data = two_databases(&dir).join("acme.ambit");
    let certs = dir.join("certs");
    run(bin().args(["tls", "self-signed", "--out"]).arg(&certs));
    let server = Server::start(&data, &[]);
    let mut s = tls(&server.addr, &certs.join("cert.pem"));
    assert!(s
        .write_all(b"AMBT\x00\x01\x00\x01")
        .and_then(|_| s.flush())
        .is_err());
}

#[test]
fn a_network_address_needs_tls_and_users() {
    let dir = tmp("network");
    let data = two_databases(&dir).join("acme.ambit");
    let out = bin()
        .arg("serve")
        .arg(&data)
        .args(["--listen", "0.0.0.0:0"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("needs TLS") && err.contains("and users"),
        "{err}"
    );

    // With TLS and users it starts; with --insecure it starts and says so.
    let certs = dir.join("certs");
    run(bin().args(["tls", "self-signed", "--out"]).arg(&certs));
    let users = dir.join("users.toml");
    add_user(&users, "nir", &[]);
    for extra in [
        vec![
            "--tls-cert".to_string(),
            certs.join("cert.pem").display().to_string(),
            "--tls-key".to_string(),
            certs.join("key.pem").display().to_string(),
            "--users".to_string(),
            users.display().to_string(),
        ],
        vec!["--insecure".to_string()],
    ] {
        let mut child = bin()
            .arg("serve")
            .arg(&data)
            .args(["--listen", "0.0.0.0:0"])
            .args(&extra)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut banner = String::new();
        BufReader::new(child.stderr.take().unwrap())
            .read_line(&mut banner)
            .unwrap();
        let _ = child.kill();
        let _ = child.wait();
        assert!(banner.contains("listening on 0.0.0.0:"), "{banner}");
        assert_eq!(
            banner.contains("INSECURE"),
            extra[0] == "--insecure",
            "{banner}"
        );
    }
}
