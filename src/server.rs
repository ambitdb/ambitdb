//! `ambitdb serve DB --listen`: a database server that programs connect to over TCP.
//!
//! The database is opened once and shared by every connection; each connection is a session
//! with its own thread. The protocol is in `docs/PROTOCOL.md` and the bytes in [`crate::wire`].
//!
//! Data changes reach the server only when a client sends `reload`: the file is opened again and
//! each connection moves to the new data at its next query, with a Notice saying so.

use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use crate::graph::{open, Graph};
use crate::query::{parse, Column, Query, Session, Sink, Value};
use crate::wire::{self, code, Body, Fields, ReadError};

/// Writes a line to standard error. Unlike `eprintln!`, it never panics: a server keeps serving
/// even when nobody reads its log any more (a closed terminal, a dropped pipe).
macro_rules! log {
    ($($arg:tt)*) => {{
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

/// What every connection shares: where the data is, and the currently open copy.
struct Shared {
    db: PathBuf,
    rules: Option<PathBuf>,
    current: RwLock<Open>,
}

#[derive(Clone)]
struct Open {
    graph: Arc<Graph>,
    /// Goes up by one on every reload, so a connection can tell its data is old.
    generation: u64,
}

/// Opens the database and serves it until the process is stopped.
pub fn run(db: &Path, rules: Option<&Path>, listen: &str) -> Result<(), String> {
    let graph = Arc::new(open(db)?);
    // Fail at start, not on the first connection, if the rule file is bad.
    Session::with_graph(graph.clone(), rules)?;
    if let Some(w) = graph.log_warning() {
        log!("note: {w}");
    }
    let shared = Arc::new(Shared {
        db: db.to_path_buf(),
        rules: rules.map(Path::to_path_buf),
        current: RwLock::new(Open {
            graph,
            generation: 0,
        }),
    });
    let listener =
        TcpListener::bind(listen).map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    {
        let g = &shared.current.read().unwrap().graph;
        log!(
            "AmbitDB {} listening on {addr}: {} things, {} connections",
            env!("CARGO_PKG_VERSION"),
            g.node_count(),
            g.edge_count()
        );
    }
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let shared = shared.clone();
        std::thread::spawn(move || {
            let peer = stream
                .peer_addr()
                .map(|a| a.to_string())
                .unwrap_or_default();
            if let Err(e) = Connection::start(stream, shared).and_then(Connection::serve) {
                log!("connection {peer}: {e}");
            }
        });
    }
    Ok(())
}

struct Connection {
    reader: BufReader<TcpStream>,
    out: BufWriter<TcpStream>,
    shared: Arc<Shared>,
    session: Session,
    generation: u64,
}

impl Connection {
    /// The opening bytes, Hello and Welcome (section 4).
    fn start(stream: TcpStream, shared: Arc<Shared>) -> Result<Connection, String> {
        let io = |e: std::io::Error| e.to_string();
        // Answers are small and a client waits for each one: send them at once, not batched by TCP.
        stream.set_nodelay(true).map_err(io)?;
        let mut reader = BufReader::new(stream.try_clone().map_err(io)?);
        let mut out = BufWriter::new(stream);

        let mut opening = [0u8; 8];
        reader.read_exact(&mut opening).map_err(io)?;
        if &opening[..4] != wire::MAGIC {
            return Err("not an AmbitDB client (wrong opening bytes); closed".into());
        }
        let major = u16::from_be_bytes([opening[4], opening[5]]);
        let minor = u16::from_be_bytes([opening[6], opening[7]]);
        if major != wire::MAJOR {
            let msg = format!("this server speaks protocol {}, not {major}", wire::MAJOR);
            send_error(&mut out, 0, code::VERSION, &msg)?;
            return Err(msg);
        }

        let (ty, body) = read(&mut reader, &mut out)?.ok_or("closed before Hello")?;
        if ty != wire::HELLO {
            let msg = "the first message must be Hello";
            send_error(&mut out, 0, code::PROTOCOL, msg)?;
            return Err(msg.into());
        }
        let mut f = Fields::new(&body);
        let hello = (|| Ok::<_, String>((f.str()?, f.str()?, f.str()?)))();
        let Ok((_client, auth, _auth_data)) = hello else {
            send_error(&mut out, 0, code::PROTOCOL, "Hello is malformed")?;
            return Err("Hello is malformed".into());
        };
        if auth != "none" {
            let msg = format!(
                "authentication '{auth}' is not supported; this server accepts only 'none'"
            );
            send_error(&mut out, 0, code::AUTH, &msg)?;
            return Err(msg);
        }

        let now = shared.current.read().unwrap().clone();
        let session = Session::with_graph(now.graph.clone(), shared.rules.as_deref())?;
        let rules = shared.rules.as_ref().map(|p| p.display().to_string());
        let mut w = Body::default();
        // Negotiates down to the version both sides speak; a no-op only while MINOR is 0.
        #[allow(clippy::unnecessary_min_or_max)]
        let minor = minor.min(wire::MINOR);
        w.u16(minor)
            .str(concat!("ambitdb ", env!("CARGO_PKG_VERSION")))
            .u64(now.graph.node_count() as u64)
            .u64(now.graph.edge_count() as u64)
            .opt_str(rules.as_deref())
            .opt_str(now.graph.log_warning());
        send(&mut out, wire::WELCOME, &w.0)?;
        out.flush().map_err(io)?;
        Ok(Connection {
            reader,
            out,
            shared,
            session,
            generation: now.generation,
        })
    }

    fn serve(mut self) -> Result<(), String> {
        loop {
            let Some((ty, body)) = read(&mut self.reader, &mut self.out)? else {
                return Ok(());
            };
            match ty {
                wire::QUERY => self.query(&body)?,
                wire::PING => {
                    let token = Fields::new(&body).u64().unwrap_or(0);
                    send(&mut self.out, wire::PONG, &token.to_be_bytes())?;
                }
                wire::TERMINATE => return Ok(()),
                wire::HELLO => {
                    send_error(&mut self.out, 0, code::PROTOCOL, "Hello was already sent")?;
                    return Err("second Hello".into());
                }
                _ => {} // an unknown message from a newer client: skipped (section 9)
            }
            self.out.flush().map_err(|e| e.to_string())?;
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
                    &mut self.out,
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
            send_error(&mut self.out, id, code::TOO_LARGE, &msg)?;
            return Err(msg);
        }
        if text.contains('\n') || text.contains('\r') {
            return send_error(
                &mut self.out,
                id,
                code::SYNTAX,
                "a query is one line; it cannot hold a line break",
            );
        }

        if text.trim().eq_ignore_ascii_case("reload") {
            return self.reload(id, started);
        }
        self.catch_up()?;

        let line = match wire::bind(&text, &params) {
            Ok(l) => l,
            Err(e) => return send_error(&mut self.out, id, code::SYNTAX, &e),
        };
        match parse(&line) {
            Err(e) => return send_error(&mut self.out, id, code::SYNTAX, &e),
            Ok(Some(Query::UseRules(_))) => {
                let msg = "the server's rules are set when it starts (--rules); pick one with 'rule NAME'";
                return send_error(&mut self.out, id, code::INVALID, msg);
            }
            Ok(_) => {}
        }

        let mut sink = WireSink {
            out: &mut self.out,
            id,
            batch: Body::default(),
            rows_in_batch: 0,
            failed: None,
        };
        let result = self.session.execute(&line, &mut sink);
        let sent = sink.finish();
        if let Some(e) = sent {
            return Err(e); // the connection itself failed while sending rows
        }
        match result {
            Ok(outcome) => {
                let o = outcome.unwrap_or_default();
                let mut d = Body::default();
                d.u32(id)
                    .u64(o.rows)
                    .opt_str(o.note.as_deref())
                    .f64(started.elapsed().as_secs_f64() * 1e3);
                send(&mut self.out, wire::DONE, &d.0)
            }
            Err(e) => send_error(&mut self.out, id, error_code(&e), &e),
        }
    }

    /// `reload`: open the file again and make it the data every connection uses next.
    fn reload(&mut self, id: u32, started: Instant) -> Result<(), String> {
        let graph = match open(&self.shared.db) {
            Ok(g) => Arc::new(g),
            Err(e) => {
                return send_error(
                    &mut self.out,
                    id,
                    code::INTERNAL,
                    &format!("reload failed, still serving the old data: {e}"),
                )
            }
        };
        if let Err(e) = Session::with_graph(graph.clone(), self.shared.rules.as_deref()) {
            return send_error(
                &mut self.out,
                id,
                code::INVALID,
                &format!("reload failed, still serving the old data: {e}"),
            );
        }
        let note = format!(
            "reloaded: {} things, {} connections",
            graph.node_count(),
            graph.edge_count()
        );
        {
            let mut cur = self.shared.current.write().unwrap();
            cur.generation += 1;
            cur.graph = graph;
        }
        log!("{note}");
        self.catch_up_quietly()?;
        let mut d = Body::default();
        d.u32(id)
            .u64(0)
            .opt_str(Some(&note))
            .f64(started.elapsed().as_secs_f64() * 1e3);
        send(&mut self.out, wire::DONE, &d.0)
    }

    /// Moves this connection to newer data after another connection's reload, and says so.
    fn catch_up(&mut self) -> Result<(), String> {
        if self.catch_up_quietly()? {
            let g = &self.session.graph;
            let msg = format!(
                "the database was reloaded: {} things, {} connections",
                g.node_count(),
                g.edge_count()
            );
            send(&mut self.out, wire::NOTICE, &Body::default().str(&msg).0)?;
        }
        Ok(())
    }

    fn catch_up_quietly(&mut self) -> Result<bool, String> {
        let now = self.shared.current.read().unwrap().clone();
        if now.generation == self.generation {
            return Ok(false);
        }
        self.session = Session::with_graph(now.graph, self.shared.rules.as_deref())?;
        self.generation = now.generation;
        Ok(true)
    }
}

/// Sends an answer's columns and rows as they are produced, in batches (section 5.2).
struct WireSink<'a> {
    out: &'a mut BufWriter<TcpStream>,
    id: u32,
    batch: Body,
    rows_in_batch: u32,
    /// The first send that failed; the rest of the answer is dropped.
    failed: Option<String>,
}

impl WireSink<'_> {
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

/// Reads the next message. `None` when the client closed the connection between messages.
fn read(
    r: &mut impl Read,
    out: &mut BufWriter<TcpStream>,
) -> Result<Option<(u8, Vec<u8>)>, String> {
    match wire::read_message(r, wire::MAX_CLIENT_MESSAGE) {
        Ok(m) => Ok(Some(m)),
        Err(ReadError::Closed) => Ok(None),
        Err(ReadError::Io(e)) => Err(e.to_string()),
        Err(ReadError::TooLarge(n)) => {
            let msg = format!(
                "a message of {n} bytes is over the limit of {}",
                wire::MAX_CLIENT_MESSAGE
            );
            send_error(out, 0, code::TOO_LARGE, &msg)?;
            Err(msg)
        }
    }
}

fn send(out: &mut BufWriter<TcpStream>, ty: u8, body: &[u8]) -> Result<(), String> {
    wire::write_message(out, ty, body).map_err(|e| e.to_string())
}

fn send_error(
    out: &mut BufWriter<TcpStream>,
    id: u32,
    code: &str,
    message: &str,
) -> Result<(), String> {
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
