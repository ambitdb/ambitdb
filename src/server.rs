//! `ambitdb serve DATA --listen`: a database server that programs connect to over TCP.
//!
//! - **Databases.** `DATA` is one database (a `.ambit` file or a CSV folder) or a folder of
//!   `NAME.ambit` files, each served as the database `NAME`. A client names the database it wants
//!   in its Hello. A `NAME.rules.toml` next to `NAME.ambit` is that database's rule file; otherwise
//!   `--rules` applies.
//! - **Users.** With `--users FILE`, every client must send a valid token (see [`crate::auth`]),
//!   and may open only the databases its user is allowed.
//! - **TLS.** With `--tls-cert` and `--tls-key`, every connection must use TLS. The server tells a
//!   TLS client from a plain one by the first byte it sends, so one port serves both kinds of
//!   reply: the TLS handshake, or an error saying TLS is required.
//! - **Safety.** Listening on anything but a loopback address needs both TLS and users, unless
//!   `--insecure` is given: the data is a map of who can reach what, and must not travel in clear
//!   text or be open to anyone on the network.
//!
//! Each database is opened once and shared by every connection to it; each connection is a
//! session with its own thread. Data changes reach the server only when a client sends `reload`.
//! The protocol is in `docs/PROTOCOL.md` and the bytes in [`crate::wire`].

use std::collections::BTreeMap;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use rustls::{ServerConfig, ServerConnection, StreamOwned};

use crate::auth::{User, Users};
use crate::graph::{open, Graph};
use crate::query::{parse, ColType, Column, Query, Session, Sink, Value};
use crate::wire::{self, code, Body, Fields, ReadError};

/// Writes a line to standard error. Unlike `eprintln!`, it never panics: a server keeps serving
/// even when nobody reads its log any more (a closed terminal, a dropped pipe).
macro_rules! log {
    ($($arg:tt)*) => {{
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

/// How long a client has to finish the TLS handshake and Hello before it is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// A wrong token is answered after this pause, to slow down anyone trying many.
const FAILED_LOGIN_PAUSE: Duration = Duration::from_millis(300);

/// What `ambitdb serve --listen` was asked to do.
pub struct Options {
    /// One database, or a folder of `.ambit` files.
    pub data: PathBuf,
    /// The rule file for databases without their own.
    pub rules: Option<PathBuf>,
    pub listen: String,
    /// The users file; without it, no login is asked for.
    pub users: Option<PathBuf>,
    /// Certificate chain and private key (PEM); without them, no TLS.
    pub tls: Option<(PathBuf, PathBuf)>,
    /// Allows listening on a network address without TLS or users.
    pub insecure: bool,
}

/// Opens the databases and serves them until the process is stopped.
pub fn run(opts: &Options) -> Result<(), String> {
    let catalog = Catalog::new(&opts.data, opts.rules.as_deref())?;
    let users = opts.users.as_deref().map(Users::load).transpose()?;
    let tls = match &opts.tls {
        Some((cert, key)) => Some(crate::tls::server_config(cert, key)?),
        None => None,
    };

    let listener = TcpListener::bind(&opts.listen)
        .map_err(|e| format!("cannot listen on {}: {e}", opts.listen))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    if !addr.ip().is_loopback() && !opts.insecure {
        let missing: Vec<&str> = [
            (tls.is_none(), "TLS (--tls-cert and --tls-key)"),
            (users.is_none(), "users (--users)"),
        ]
        .iter()
        .filter(|(m, _)| *m)
        .map(|(_, what)| *what)
        .collect();
        if !missing.is_empty() {
            return Err(format!(
                "listening on {addr} lets other machines connect, so it needs {}. \
                 Listen on 127.0.0.1 instead, or add --insecure if you really mean it",
                missing.join(" and ")
            ));
        }
    }

    let summary = catalog.summary();
    let mut extras = Vec::new();
    if tls.is_some() {
        extras.push("TLS required".to_string());
    }
    if let Some(u) = &users {
        extras.push(format!("{} users", u.users.len()));
    }
    if !addr.ip().is_loopback() && opts.insecure && (tls.is_none() || users.is_none()) {
        extras.push("INSECURE: open to the network".to_string());
    }
    let extras = if extras.is_empty() {
        String::new()
    } else {
        format!(" ({})", extras.join(", "))
    };
    log!(
        "AmbitDB {} listening on {addr}: {summary}{extras}",
        env!("CARGO_PKG_VERSION")
    );

    let shared = Arc::new(Shared {
        catalog,
        users,
        tls,
    });
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let shared = shared.clone();
        std::thread::spawn(move || {
            let peer = stream
                .peer_addr()
                .map(|a| a.to_string())
                .unwrap_or_default();
            match Connection::start(stream, shared, &peer) {
                Ok(c) => {
                    if let Err(e) = c.serve() {
                        log!("connection {peer}: {e}");
                    }
                }
                Err(e) => log!("connection {peer}: {e}"),
            }
        });
    }
    Ok(())
}

/// Whether `name` can name a database: 1 to 64 letters, digits, `_`, `-` or `.`, not starting
/// with `.`. This also keeps a name from reaching outside the data folder.
pub fn valid_database_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c))
}

// ---------------------------------------------------------------- the databases

/// What every connection shares.
struct Shared {
    catalog: Catalog,
    users: Option<Users>,
    tls: Option<Arc<ServerConfig>>,
}

/// The databases a server serves.
struct Catalog {
    /// One database, or a folder whose `NAME.ambit` files are databases.
    source: Source,
    rules: Option<PathBuf>,
    dbs: RwLock<BTreeMap<String, Arc<Database>>>,
}

enum Source {
    Single(String),
    Folder(PathBuf),
}

/// One database and its currently open copy.
struct Database {
    name: String,
    path: PathBuf,
    rules: Option<PathBuf>,
    current: RwLock<Open>,
}

#[derive(Clone)]
struct Open {
    graph: Arc<Graph>,
    /// Goes up by one on every reload, so a connection can tell its data is old.
    generation: u64,
}

impl Database {
    fn open(name: String, path: PathBuf, rules: Option<PathBuf>) -> Result<Database, String> {
        let graph = Arc::new(open(&path)?);
        // Fail now, not on the first connection, if the rule file is bad.
        Session::with_graph(graph.clone(), rules.as_deref())?;
        if let Some(w) = graph.log_warning() {
            log!("note: database {name}: {w}");
        }
        Ok(Database {
            name,
            path,
            rules,
            current: RwLock::new(Open {
                graph,
                generation: 0,
            }),
        })
    }

    fn now(&self) -> Open {
        self.current.read().unwrap().clone()
    }
}

impl Catalog {
    fn new(data: &Path, rules: Option<&Path>) -> Result<Catalog, String> {
        let single = !data.is_dir() || data.join("nodes.csv").exists();
        let mut dbs = BTreeMap::new();
        let source = if single {
            let name = data
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| valid_database_name(s))
                .unwrap_or("default")
                .to_string();
            dbs.insert(
                name.clone(),
                Arc::new(Database::open(
                    name.clone(),
                    data.to_path_buf(),
                    rules.map(Path::to_path_buf),
                )?),
            );
            Source::Single(name)
        } else {
            let names = folder_names(data)?;
            if names.is_empty() {
                return Err(format!(
                    "{} holds no .ambit files (and no nodes.csv); there is nothing to serve",
                    data.display()
                ));
            }
            for name in names {
                let db = Database::open(
                    name.clone(),
                    data.join(format!("{name}.ambit")),
                    db_rules(data, &name, rules),
                )?;
                dbs.insert(name, Arc::new(db));
            }
            Source::Folder(data.to_path_buf())
        };
        Ok(Catalog {
            source,
            rules: rules.map(Path::to_path_buf),
            dbs: RwLock::new(dbs),
        })
    }

    /// The database a client asked for. An empty name means the only database, when there is
    /// one. In a folder, a database added after the server started is opened on first use.
    fn get(&self, name: &str) -> Result<Arc<Database>, String> {
        if name.is_empty() {
            let dbs = self.dbs.read().unwrap();
            if dbs.len() == 1 {
                return Ok(dbs.values().next().unwrap().clone());
            }
            return Err(format!(
                "this server has several databases; choose one of: {}",
                self.names().join(", ")
            ));
        }
        if let Some(db) = self.dbs.read().unwrap().get(name) {
            return Ok(db.clone());
        }
        let not_found = || {
            format!(
                "there is no database '{name}'; there are: {}",
                self.names().join(", ")
            )
        };
        let Source::Folder(dir) = &self.source else {
            return Err(not_found());
        };
        let path = dir.join(format!("{name}.ambit"));
        if !valid_database_name(name) || !path.is_file() {
            return Err(not_found());
        }
        let db = Arc::new(Database::open(
            name.to_string(),
            path,
            db_rules(dir, name, self.rules.as_deref()),
        )?);
        log!("opened database {name}");
        Ok(self
            .dbs
            .write()
            .unwrap()
            .entry(name.to_string())
            .or_insert(db)
            .clone())
    }

    /// Every database name, including files added to the folder since the server started.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.dbs.read().unwrap().keys().cloned().collect();
        if let Source::Folder(dir) = &self.source {
            if let Ok(more) = folder_names(dir) {
                names.extend(more);
            }
        }
        names.sort();
        names.dedup();
        names
    }

    fn summary(&self) -> String {
        let dbs = self.dbs.read().unwrap();
        match &self.source {
            Source::Single(name) => {
                let g = &dbs[name].now().graph;
                format!("{} things, {} connections", g.node_count(), g.edge_count())
            }
            Source::Folder(_) => {
                let names: Vec<&str> = dbs.keys().map(String::as_str).collect();
                format!("{} databases ({})", names.len(), names.join(", "))
            }
        }
    }
}

/// The names of the `NAME.ambit` files in `dir`.
fn folder_names(dir: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for entry in
        std::fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?
    {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().and_then(|e| e.to_str()) == Some("ambit") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if valid_database_name(stem) {
                    names.push(stem.to_string());
                }
            }
        }
    }
    names.sort();
    Ok(names)
}

/// `NAME.rules.toml` next to the database if it exists, else the server's `--rules`.
fn db_rules(dir: &Path, name: &str, fallback: Option<&Path>) -> Option<PathBuf> {
    let own = dir.join(format!("{name}.rules.toml"));
    if own.is_file() {
        Some(own)
    } else {
        fallback.map(Path::to_path_buf)
    }
}

// ---------------------------------------------------------------- the byte stream

/// A client's connection, plain or TLS. Writes are collected and sent on `flush`, so one answer
/// leaves in as few TCP packets (and TLS records) as possible.
struct Conn {
    stream: Stream,
    out: Vec<u8>,
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl Conn {
    fn tcp(&self) -> &TcpStream {
        match &self.stream {
            Stream::Plain(s) => s,
            Stream::Tls(s) => &s.sock,
        }
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.stream {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.out.extend_from_slice(buf);
        if self.out.len() >= 1 << 16 {
            self.send_out()?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.send_out()?;
        match &mut self.stream {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

impl Conn {
    fn send_out(&mut self) -> std::io::Result<()> {
        if self.out.is_empty() {
            return Ok(());
        }
        match &mut self.stream {
            Stream::Plain(s) => s.write_all(&self.out)?,
            Stream::Tls(s) => s.write_all(&self.out)?,
        }
        self.out.clear();
        Ok(())
    }
}

// ---------------------------------------------------------------- one connection

struct Connection {
    io: BufReader<Conn>,
    db: Arc<Database>,
    session: Session,
    generation: u64,
    user: Option<User>,
    shared: Arc<Shared>,
}

impl Connection {
    /// TLS (when required), the opening bytes, Hello and Welcome (section 4).
    fn start(stream: TcpStream, shared: Arc<Shared>, peer: &str) -> Result<Connection, String> {
        let io = |e: std::io::Error| e.to_string();
        // Answers are small and a client waits for each one: send them at once, not batched by TCP.
        stream.set_nodelay(true).map_err(io)?;
        stream
            .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
            .map_err(io)?;

        // A TLS connection starts with a handshake record (0x16); an AmbitDB one with "AMBT".
        let mut first = [0u8; 1];
        if stream.peek(&mut first).map_err(io)? == 0 {
            return Err("closed before sending anything".into());
        }
        let wants_tls = first[0] == 0x16;
        let conn = match (&shared.tls, wants_tls) {
            (Some(cfg), true) => {
                let tls = ServerConnection::new(cfg.clone()).map_err(|e| e.to_string())?;
                Conn {
                    stream: Stream::Tls(Box::new(StreamOwned::new(tls, stream))),
                    out: Vec::new(),
                }
            }
            (None, true) => return Err(
                "the client started TLS, but this server has no certificate (--tls-cert); closed"
                    .into(),
            ),
            (_, false) => Conn {
                stream: Stream::Plain(stream),
                out: Vec::new(),
            },
        };
        let mut io_ = BufReader::new(conn);

        let mut opening = [0u8; 8];
        io_.read_exact(&mut opening)
            .map_err(|e| format!("during the TLS handshake or opening bytes: {e}"))?;
        if &opening[..4] != wire::MAGIC {
            return Err("not an AmbitDB client (wrong opening bytes); closed".into());
        }
        let major = u16::from_be_bytes([opening[4], opening[5]]);
        let minor = u16::from_be_bytes([opening[6], opening[7]]);
        let out = io_.get_mut();
        if major != wire::MAJOR {
            let msg = format!("this server speaks protocol {}, not {major}", wire::MAJOR);
            send_error(out, 0, code::VERSION, &msg)?;
            return Err(msg);
        }
        if shared.tls.is_some() && !wants_tls {
            let msg = "this server requires TLS; connect with TLS turned on";
            send_error(out, 0, code::AUTH, msg)?;
            return Err(msg.into());
        }

        let (ty, body) = match wire::read_message(&mut io_, wire::MAX_CLIENT_MESSAGE) {
            Ok(m) => m,
            Err(ReadError::Closed) => return Err("closed before Hello".into()),
            Err(ReadError::Io(e)) => return Err(e.to_string()),
            Err(ReadError::TooLarge(n)) => {
                let msg = format!("a Hello of {n} bytes is over the limit");
                send_error(io_.get_mut(), 0, code::TOO_LARGE, &msg)?;
                return Err(msg);
            }
        };
        let out = io_.get_mut();
        if ty != wire::HELLO {
            let msg = "the first message must be Hello";
            send_error(out, 0, code::PROTOCOL, msg)?;
            return Err(msg.into());
        }
        let mut f = Fields::new(&body);
        let hello = (|| {
            let client = f.str()?;
            let auth = f.str()?;
            let auth_data = f.str()?;
            // Added in protocol 1.1; a 1.0 client sends nothing here.
            let database = if f.is_empty() {
                String::new()
            } else {
                f.str()?
            };
            Ok::<_, String>((client, auth, auth_data, database))
        })();
        let Ok((client, auth, auth_data, database)) = hello else {
            send_error(out, 0, code::PROTOCOL, "Hello is malformed")?;
            return Err("Hello is malformed".into());
        };

        // Who is this?
        let user = match (&shared.users, auth.as_str()) {
            (None, "none") => None,
            (None, _) => {
                let msg = "this server has no users; connect without a password or token";
                send_error(out, 0, code::AUTH, msg)?;
                return Err(msg.into());
            }
            (Some(_), "none") => {
                let msg = "this server needs a token: send it as the password";
                send_error(out, 0, code::AUTH, msg)?;
                return Err(msg.into());
            }
            (Some(users), "token") => match users.check(&auth_data) {
                Some(u) => Some(u.clone()),
                None => {
                    std::thread::sleep(FAILED_LOGIN_PAUSE);
                    let msg = "the token is not valid";
                    send_error(out, 0, code::AUTH, msg)?;
                    return Err(format!("{msg} (client {client})"));
                }
            },
            (Some(_), other) => {
                let msg = format!("authentication '{other}' is not supported; use 'token'");
                send_error(out, 0, code::AUTH, &msg)?;
                return Err(msg);
            }
        };

        // Which database?
        let db = match shared.catalog.get(&database) {
            Ok(db) => db,
            Err(msg) => {
                send_error(out, 0, code::NOT_FOUND, &msg)?;
                return Err(msg);
            }
        };
        if let Some(u) = &user {
            if !u.may_open(&db.name) {
                let msg = format!(
                    "the user '{}' may not open the database '{}'",
                    u.name, db.name
                );
                send_error(out, 0, code::AUTH, &msg)?;
                return Err(msg);
            }
        }

        let now = db.now();
        let session = Session::with_graph(now.graph.clone(), db.rules.as_deref())?;
        let rules = db.rules.as_ref().map(|p| p.display().to_string());
        let mut w = Body::default();
        w.u16(minor.min(wire::MINOR))
            .str(concat!("ambitdb ", env!("CARGO_PKG_VERSION")))
            .u64(now.graph.node_count() as u64)
            .u64(now.graph.edge_count() as u64)
            .opt_str(rules.as_deref())
            .opt_str(now.graph.log_warning())
            // Added in protocol 1.1; a 1.0 client ignores them (section 9).
            .str(&db.name)
            .opt_str(user.as_ref().map(|u| u.name.as_str()));
        send(out, wire::WELCOME, &w.0)?;
        out.flush().map_err(io)?;
        out.tcp().set_read_timeout(None).map_err(io)?;
        let who = user
            .as_ref()
            .map_or(String::new(), |u| format!(" as {}", u.name));
        let how = if wants_tls { " over TLS" } else { "" };
        log!("connection {peer}: {client}{who} opened {}{how}", db.name);
        Ok(Connection {
            io: io_,
            db,
            session,
            generation: now.generation,
            user,
            shared,
        })
    }

    fn serve(mut self) -> Result<(), String> {
        loop {
            let Some((ty, body)) = self.read()? else {
                return Ok(());
            };
            match ty {
                wire::QUERY => self.query(&body)?,
                wire::PING => {
                    let token = Fields::new(&body).u64().unwrap_or(0);
                    send(self.out(), wire::PONG, &token.to_be_bytes())?;
                }
                wire::TERMINATE => return Ok(()),
                wire::HELLO => {
                    send_error(self.out(), 0, code::PROTOCOL, "Hello was already sent")?;
                    return Err("second Hello".into());
                }
                _ => {} // an unknown message from a newer client: skipped (section 9)
            }
            self.out().flush().map_err(|e| e.to_string())?;
        }
    }

    fn out(&mut self) -> &mut Conn {
        self.io.get_mut()
    }

    /// Reads the next message. `None` when the client closed the connection between messages.
    fn read(&mut self) -> Result<Option<(u8, Vec<u8>)>, String> {
        match wire::read_message(&mut self.io, wire::MAX_CLIENT_MESSAGE) {
            Ok(m) => Ok(Some(m)),
            Err(ReadError::Closed) => Ok(None),
            // A TLS client that hangs up without saying goodbye.
            Err(ReadError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
            Err(ReadError::Io(e)) => Err(e.to_string()),
            Err(ReadError::TooLarge(n)) => {
                let msg = format!(
                    "a message of {n} bytes is over the limit of {}",
                    wire::MAX_CLIENT_MESSAGE
                );
                send_error(self.out(), 0, code::TOO_LARGE, &msg)?;
                Err(msg)
            }
        }
    }

    /// One Query: its answer, ending in Done or Error (section 5.2).
    fn query(&mut self, body: &[u8]) -> Result<(), String> {
        let started = Instant::now();
        let mut f = Fields::new(body);
        let parsed = (|| -> Result<(u32, String, Vec<String>), String> {
            let id = f.u32()?;
            let text = f.str()?;
            let n = f.u16()?;
            let params = (0..n).map(|_| f.str()).collect::<Result<_, _>>()?;
            Ok((id, text, params))
        })();
        let (id, text, params) = match parsed {
            Ok(q) => q,
            Err(e) => {
                send_error(
                    self.out(),
                    0,
                    code::PROTOCOL,
                    &format!("Query is malformed: {e}"),
                )?;
                return Err(e);
            }
        };
        if text.len() > wire::MAX_QUERY_TEXT {
            let msg = format!(
                "query text is {} bytes; the limit is {}",
                text.len(),
                wire::MAX_QUERY_TEXT
            );
            send_error(self.out(), id, code::TOO_LARGE, &msg)?;
            return Err(msg);
        }
        if text.contains('\n') || text.contains('\r') {
            return send_error(
                self.out(),
                id,
                code::SYNTAX,
                "a query is one line; it cannot hold a line break",
            );
        }

        let command = text.trim().trim_end_matches(';').trim();
        if command.eq_ignore_ascii_case("reload") {
            return self.reload(id, started);
        }
        if command.eq_ignore_ascii_case("databases") {
            return self.databases(id, started);
        }
        self.catch_up()?;

        let line = match wire::bind(&text, &params) {
            Ok(l) => l,
            Err(e) => return send_error(self.out(), id, code::SYNTAX, &e),
        };
        match parse(&line) {
            Err(e) => return send_error(self.out(), id, code::SYNTAX, &e),
            Ok(Some(Query::UseRules(_))) => {
                let msg = "the server's rules are set when it starts (--rules); pick one with 'rule NAME'";
                return send_error(self.out(), id, code::INVALID, msg);
            }
            Ok(_) => {}
        }

        let mut sink = WireSink::new(self.io.get_mut(), id);
        let result = self.session.execute(&line, &mut sink);
        if let Some(e) = sink.finish() {
            return Err(e); // the connection itself failed while sending rows
        }
        match result {
            Ok(outcome) => {
                let o = outcome.unwrap_or_default();
                self.done(id, o.rows, o.note.as_deref(), started)
            }
            Err(e) => send_error(self.out(), id, error_code(&e), &e),
        }
    }

    fn done(
        &mut self,
        id: u32,
        rows: u64,
        note: Option<&str>,
        started: Instant,
    ) -> Result<(), String> {
        let mut d = Body::default();
        d.u32(id)
            .u64(rows)
            .opt_str(note)
            .f64(started.elapsed().as_secs_f64() * 1e3);
        send(self.out(), wire::DONE, &d.0)
    }

    /// `databases`: the databases this connection's user may open (section 5.1).
    fn databases(&mut self, id: u32, started: Instant) -> Result<(), String> {
        const COLS: [Column; 4] = [
            Column {
                name: "name",
                ty: ColType::Text,
            },
            Column {
                name: "things",
                ty: ColType::Int,
            },
            Column {
                name: "connections",
                ty: ColType::Int,
            },
            Column {
                name: "current",
                ty: ColType::Text,
            },
        ];
        let shared = self.shared.clone();
        let names: Vec<String> = shared
            .catalog
            .names()
            .into_iter()
            .filter(|n| self.user.as_ref().is_none_or(|u| u.may_open(n)))
            .collect();
        let current = self.db.name.clone();
        let mut sink = WireSink::new(self.io.get_mut(), id);
        let _ = sink.columns(&COLS);
        let mut rows = 0;
        for name in names {
            let (things, edges) = match shared.catalog.get(&name) {
                Ok(db) => {
                    let g = db.now().graph;
                    (
                        Value::Int(g.node_count() as i64),
                        Value::Int(g.edge_count() as i64),
                    )
                }
                Err(_) => (Value::Null, Value::Null), // a file that cannot be opened
            };
            let here = if name == current { "yes" } else { "" };
            let _ = sink.row(vec![
                Value::Text(name),
                things,
                edges,
                Value::Text(here.into()),
            ]);
            rows += 1;
        }
        if let Some(e) = sink.finish() {
            return Err(e);
        }
        let note = format!("connected to {current}");
        self.done(id, rows, Some(&note), started)
    }

    /// `reload`: open this connection's database again and make it the data every connection to
    /// it uses next.
    fn reload(&mut self, id: u32, started: Instant) -> Result<(), String> {
        let graph = match open(&self.db.path) {
            Ok(g) => Arc::new(g),
            Err(e) => {
                let msg = format!("reload failed, still serving the old data: {e}");
                return send_error(self.out(), id, code::INTERNAL, &msg);
            }
        };
        if let Err(e) = Session::with_graph(graph.clone(), self.db.rules.as_deref()) {
            let msg = format!("reload failed, still serving the old data: {e}");
            return send_error(self.out(), id, code::INVALID, &msg);
        }
        let note = format!(
            "reloaded {}: {} things, {} connections",
            self.db.name,
            graph.node_count(),
            graph.edge_count()
        );
        {
            let mut cur = self.db.current.write().unwrap();
            cur.generation += 1;
            cur.graph = graph;
        }
        log!("{note}");
        self.catch_up_quietly()?;
        self.done(id, 0, Some(&note), started)
    }

    /// Moves this connection to newer data after another connection's reload, and says so.
    fn catch_up(&mut self) -> Result<(), String> {
        if self.catch_up_quietly()? {
            let g = &self.session.graph;
            let msg = format!(
                "the database {} was reloaded: {} things, {} connections",
                self.db.name,
                g.node_count(),
                g.edge_count()
            );
            send(self.out(), wire::NOTICE, &Body::default().str(&msg).0)?;
        }
        Ok(())
    }

    fn catch_up_quietly(&mut self) -> Result<bool, String> {
        let now = self.db.now();
        if now.generation == self.generation {
            return Ok(false);
        }
        self.session = Session::with_graph(now.graph, self.db.rules.as_deref())?;
        self.generation = now.generation;
        Ok(true)
    }
}

/// Sends an answer's columns and rows as they are produced, in batches (section 5.2).
struct WireSink<'a> {
    out: &'a mut Conn,
    id: u32,
    batch: Body,
    rows_in_batch: u32,
    /// The first send that failed; the rest of the answer is dropped.
    failed: Option<String>,
}

impl<'a> WireSink<'a> {
    fn new(out: &'a mut Conn, id: u32) -> Self {
        WireSink {
            out,
            id,
            batch: Body::default(),
            rows_in_batch: 0,
            failed: None,
        }
    }

    fn flush_rows(&mut self) -> Result<(), String> {
        if self.rows_in_batch == 0 {
            return Ok(());
        }
        let mut head = Body::default();
        head.u32(self.id).u32(self.rows_in_batch);
        let io = |e: std::io::Error| e.to_string();
        self.out.write_all(&[wire::ROWS]).map_err(io)?;
        self.out
            .write_all(&((head.0.len() + self.batch.0.len()) as u32).to_be_bytes())
            .map_err(io)?;
        self.out.write_all(&head.0).map_err(io)?;
        self.out.write_all(&self.batch.0).map_err(io)?;
        self.batch.0.clear();
        self.rows_in_batch = 0;
        Ok(())
    }

    /// Sends the rows still waiting. Returns the error if the connection failed at any point.
    fn finish(mut self) -> Option<String> {
        if self.failed.is_none() {
            if let Err(e) = self.flush_rows() {
                self.failed = Some(e);
            }
        }
        self.failed
    }
}

impl Sink for WireSink<'_> {
    fn columns(&mut self, cols: &[Column]) -> Result<(), String> {
        let mut b = Body::default();
        b.u32(self.id).columns(cols);
        send(self.out, wire::COLUMNS, &b.0).inspect_err(|e| self.failed = Some(e.clone()))
    }

    fn row(&mut self, row: Vec<Value>) -> Result<(), String> {
        for v in &row {
            self.batch.value(v);
        }
        self.rows_in_batch += 1;
        if self.batch.0.len() >= wire::ROWS_BATCH_BYTES {
            self.flush_rows()
                .inspect_err(|e| self.failed = Some(e.clone()))?;
        }
        Ok(())
    }
}

fn send(out: &mut impl Write, ty: u8, body: &[u8]) -> Result<(), String> {
    wire::write_message(out, ty, body).map_err(|e| e.to_string())
}

fn send_error(out: &mut impl Write, id: u32, code: &str, message: &str) -> Result<(), String> {
    let mut b = Body::default();
    b.u32(id).str(code).str(message);
    send(out, wire::ERROR, &b.0)?;
    out.flush().map_err(|e| e.to_string())
}

/// A stable code for a query error. The engine reports errors as sentences, so the few that
/// mean "this does not exist" are recognised by their wording.
fn error_code(message: &str) -> &'static str {
    let m = message.to_ascii_lowercase();
    if m.starts_with("no thing")
        || m.starts_with("no rule")
        || m.contains("cannot read")
        || m.contains("not found")
    {
        code::NOT_FOUND
    } else {
        code::INVALID
    }
}
