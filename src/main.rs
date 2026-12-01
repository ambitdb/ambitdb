use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, Subcommand};

use ambitdb::batch::{default_threads, par_chunks, starting_points};
use ambitdb::diff::{diff_from, diff_to, Diff};
use ambitdb::graph::{load_dir, open, Graph, NodeId};
use ambitdb::log::{commit, read_change_file, sync_changes, Change, Lock};
use ambitdb::output::{CsvSink, JsonLinesSink, TableSink};
use ambitdb::query::{Collect, Outcome, Session, Value};
use ambitdb::rules::{any_path, load_rules, Rule};
use ambitdb::time::{format_date, parse_date, today};
use ambitdb::walk::{render_path, Hop, Walker};

#[derive(Parser)]
#[command(
    name = "ambitdb",
    version,
    about = "Who can reach what, today or on any past date."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args)]
struct Common {
    /// A .ambit file, or a folder with nodes.csv and edges.csv.
    data: PathBuf,
    /// Day to look at (YYYY-MM-DD). Without it, only connections that have not ended count.
    #[arg(long)]
    at: Option<String>,
    /// Rule file (TOML). Without it, any connection can be followed forward.
    #[arg(long)]
    rules: Option<PathBuf>,
    /// Use only the rule with this name from the rule file.
    #[arg(long)]
    rule: Option<String>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Format {
    Table,
    Csv,
    Json,
}

#[derive(Subcommand)]
enum UserAction {
    /// Add a user and print its new token. The token is shown only this once.
    Add {
        /// The users file; created if missing.
        file: PathBuf,
        #[arg(long)]
        name: String,
        /// A database the user may open; repeat for several. Without it: every database.
        #[arg(long = "database")]
        databases: Vec<String>,
    },
    /// Remove a user; its token stops working when the server restarts.
    Remove {
        file: PathBuf,
        #[arg(long)]
        name: String,
    },
    /// List users and the databases they may open (never their tokens).
    List { file: PathBuf },
}

#[derive(Subcommand)]
enum TlsAction {
    /// Write cert.pem and key.pem: a self-signed certificate, for testing and private networks.
    SelfSigned {
        /// Folder to write into.
        #[arg(long)]
        out: PathBuf,
        /// A host name or IP address clients will connect to; repeat for several.
        /// Without it: localhost and 127.0.0.1.
        #[arg(long = "host")]
        hosts: Vec<String>,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// List everything one thing can reach.
    Reach {
        #[command(flatten)]
        common: Common,
        /// Id or exact name of the starting thing.
        #[arg(long)]
        from: String,
        /// Also show one path to each result.
        #[arg(long)]
        why: bool,
    },
    /// What changed between two days, and which connections caused it.
    Diff {
        /// A .ambit file, or a folder with nodes.csv and edges.csv.
        data: PathBuf,
        /// First day (YYYY-MM-DD).
        #[arg(long)]
        since: String,
        /// Second day (YYYY-MM-DD). Without it: today, meaning connections that have not ended.
        #[arg(long)]
        until: Option<String>,
        /// What this thing gained or lost access to.
        #[arg(long)]
        from: Option<String>,
        /// Which things gained or lost a path to this one.
        #[arg(long)]
        to: Option<String>,
        /// Rule file (TOML). Without it, any connection can be followed forward.
        #[arg(long)]
        rules: Option<PathBuf>,
        /// Use only the rule with this name from the rule file.
        #[arg(long)]
        rule: Option<String>,
        /// With --to alone: explain at most this many changes of each kind.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show how one thing reaches another, step by step.
    Paths {
        #[command(flatten)]
        common: Common,
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
    },
    /// Compute every (start, end) pair the rules allow, from every allowed starting point.
    Pairs {
        #[command(flatten)]
        common: Common,
        /// Write the pairs as CSV to this file instead of standard output.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Only count the pairs; write nothing. Used for timing the walk.
        #[arg(long, conflicts_with = "out")]
        count: bool,
        /// Threads to walk with. Defaults to the number of CPU cores.
        #[arg(long)]
        threads: Option<usize>,
    },
    /// Write a made-up company of any size (nodes.csv, edges.csv, rules.toml) into a folder.
    Generate {
        /// Folder to write into.
        out: PathBuf,
        /// Number of people. The company gets about 10.5 connections per person.
        #[arg(long, default_value_t = 10_000)]
        people: u64,
        /// Random seed; the same seed always gives the same company.
        #[arg(long, default_value_t = 1)]
        seed: u64,
    },
    /// Open a database and ask questions interactively. Type help for the query language.
    Shell {
        /// A .ambit file, or a folder with nodes.csv and edges.csv.
        db: PathBuf,
        /// Rule file (TOML) to start with.
        #[arg(long)]
        rules: Option<PathBuf>,
    },
    /// Answer queries: as JSON lines on standard input, or as a network server with --listen.
    Serve {
        /// A .ambit file, a folder with nodes.csv and edges.csv, or (with --listen) a folder of
        /// NAME.ambit files served as databases called NAME.
        db: PathBuf,
        /// Rule file (TOML) to start with. With --listen, a NAME.rules.toml next to NAME.ambit wins.
        #[arg(long)]
        rules: Option<PathBuf>,
        /// Run as a network server (docs/PROTOCOL.md) instead of reading standard input.
        /// Without an address: 127.0.0.1:7744.
        #[arg(long, value_name = "ADDRESS", num_args = 0..=1, default_missing_value = "127.0.0.1:7744")]
        listen: Option<String>,
        /// Users file (made with `ambitdb user add`): every client must log in with a token.
        #[arg(long, requires = "listen")]
        users: Option<PathBuf>,
        /// TLS certificate chain (PEM): every client must use TLS. Needs --tls-key.
        #[arg(long, requires_all = ["listen", "tls_key"])]
        tls_cert: Option<PathBuf>,
        /// TLS private key (PEM) for --tls-cert.
        #[arg(long, requires = "tls_cert")]
        tls_key: Option<PathBuf>,
        /// Allow listening on a network address without TLS or users. Anyone who can reach the
        /// port can then read the data.
        #[arg(long, requires = "listen")]
        insecure: bool,
    },
    /// Manage the users of a network server (the file given to `serve --users`).
    User {
        #[command(subcommand)]
        action: UserAction,
    },
    /// Make TLS certificates for a network server.
    Tls {
        #[command(subcommand)]
        action: TlsAction,
    },
    /// Run one query, for example: ambitdb query co.ambit "reach from key at 2026-11-10".
    Query {
        /// A .ambit file, or a folder with nodes.csv and edges.csv.
        db: PathBuf,
        /// The query text.
        text: String,
        /// Rule file (TOML).
        #[arg(long)]
        rules: Option<PathBuf>,
        /// Output format.
        #[arg(long, value_enum, default_value_t = Format::Table)]
        format: Format,
    },
    /// Record today's state: compare a full copy of the current things and connections with the
    /// database, start new connections and end missing ones on --day.
    Sync {
        /// The .ambit file to update.
        db: PathBuf,
        /// Folder with today's nodes.csv and edges.csv.
        current: PathBuf,
        /// The day the state was seen (YYYY-MM-DD). Defaults to today.
        #[arg(long)]
        day: Option<String>,
        /// Show the changes without recording them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Record explicit changes from a CSV file with an `op` column (add, connect, disconnect).
    Apply {
        /// The .ambit file to update.
        db: PathBuf,
        /// The change file (CSV).
        changes: PathBuf,
        /// Day for rows with no `day` value (YYYY-MM-DD). Defaults to today.
        #[arg(long)]
        day: Option<String>,
    },
    /// Fold the change log into a new .ambit file and remove the log.
    Compact {
        /// The .ambit file to compact.
        db: PathBuf,
    },
    /// Read a folder of CSV files and write a .ambit file, which opens instantly.
    Import {
        /// Folder with nodes.csv and edges.csv.
        data: PathBuf,
        /// The .ambit file to write.
        #[arg(long)]
        out: PathBuf,
    },
    /// Show what is in a .ambit file or data folder.
    Stats {
        /// A .ambit file, or a folder with nodes.csv and edges.csv.
        data: PathBuf,
    },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    match cli.cmd {
        Cmd::Reach { common, from, why } => {
            let (g, rules, at) = setup(&common)?;
            let src = g.find(&from)?;
            let results = reach_all_rules(&g, &rules, src, at, why);
            let when = when(&common.at);
            if results.is_empty() {
                println!("{} reaches nothing{when}.", g.name(src));
                return Ok(ExitCode::SUCCESS);
            }
            let noun = if results.len() == 1 {
                "thing"
            } else {
                "things"
            };
            println!(
                "{} {noun} reachable from {}{when}",
                results.len(),
                g.name(src)
            );
            let show_rules = rules.len() > 1;
            for r in &results {
                let mut line = format!("  {}  ({})", g.name(r.node), g.type_name(r.node));
                if show_rules {
                    line.push_str(&format!("  via {}", r.rules.join(", ")));
                }
                println!("{line}");
                if let Some(path) = &r.path {
                    println!("      {}", render_path(&g, src, path));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Diff {
            data,
            since,
            until,
            from,
            to,
            rules,
            rule,
            limit,
        } => {
            let (g, rules, _) = setup(&Common {
                data,
                at: None,
                rules,
                rule,
            })?;
            let before = Some(parse_date(&since)?);
            let after = until.as_deref().map(parse_date).transpose()?;
            if let (Some(b), Some(a)) = (before, after) {
                if b >= a {
                    return Err("--since must be an earlier day than --until".into());
                }
            }
            let span = format!(
                "between {since} and {}",
                until.as_deref().unwrap_or("today")
            );
            match (from, to) {
                (None, None) => Err("diff needs --from, --to, or both".into()),
                (Some(from), to) => {
                    let src = g.find(&from)?;
                    let dst = to.map(|t| g.find(&t)).transpose()?;
                    let mut d = diff_from(&g, &rules, src, before, after);
                    match dst {
                        Some(dst) => {
                            d.gained.retain(|c| c.node == dst);
                            d.lost.retain(|c| c.node == dst);
                            d.gained_total = d.gained.len();
                            d.lost_total = d.lost.len();
                            let what = if !d.gained.is_empty() {
                                "a path opened"
                            } else if !d.lost.is_empty() {
                                "the path closed"
                            } else {
                                "no change"
                            };
                            println!("{} -> {}, {span}: {what}.", g.name(src), g.name(dst));
                        }
                        None => println!(
                            "{}, {span}: gained {}, lost {}.",
                            g.name(src),
                            d.gained_total,
                            d.lost_total
                        ),
                    }
                    print_changes(&g, &rules, &d, Some(src));
                    Ok(ExitCode::SUCCESS)
                }
                (None, Some(to)) => {
                    let dst = g.find(&to)?;
                    let d = diff_to(&g, &rules, dst, before, after, limit);
                    println!(
                        "Paths to {}, {span}: {} gained one, {} lost one.",
                        g.name(dst),
                        d.gained_total,
                        d.lost_total
                    );
                    print_changes(&g, &rules, &d, None);
                    Ok(ExitCode::SUCCESS)
                }
            }
        }
        Cmd::Paths { common, from, to } => {
            let (g, rules, at) = setup(&common)?;
            let src = g.find(&from)?;
            let dst = g.find(&to)?;
            let mut walker = Walker::new();
            for rule in &rules {
                let found = walker.run(&g, rule, src, at, true);
                if let Some(f) = found.into_iter().find(|f| f.node == dst) {
                    let via = if rules.len() > 1 {
                        format!("  (rule: {})", rule.name)
                    } else {
                        String::new()
                    };
                    println!(
                        "{}{via}",
                        render_path(&g, src, f.path.as_deref().unwrap_or_default())
                    );
                    return Ok(ExitCode::SUCCESS);
                }
            }
            println!(
                "No path from {} to {}{}.",
                g.name(src),
                g.name(dst),
                when(&common.at)
            );
            Ok(ExitCode::from(1))
        }
        Cmd::Generate { out, people, seed } => {
            let started = Instant::now();
            let s = ambitdb::generate::generate(&out, people, seed)?;
            eprintln!(
                "Wrote {} things and {} connections to {} in {:.1} s.",
                s.nodes,
                s.edges,
                out.display(),
                started.elapsed().as_secs_f64()
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Pairs {
            common,
            out,
            count,
            threads,
        } => {
            let threads = threads.unwrap_or_else(default_threads);
            let started = Instant::now();
            let (g, rules, at) = setup(&common)?;
            let loaded = started.elapsed();
            let walk_started = Instant::now();
            let (starts, pairs) = if count {
                count_pairs(&g, &rules, at, threads)
            } else {
                write_pairs(&g, &rules, at, out.as_deref(), threads)?
            };
            eprintln!(
                "{starts} starting points, {pairs} pairs. Load {:.0} ms, walk {:.0} ms on {threads} threads.",
                loaded.as_secs_f64() * 1e3,
                walk_started.elapsed().as_secs_f64() * 1e3
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Shell { db, rules } => {
            let mut session = Session::open(&db, rules.as_deref())?;
            if let Some(w) = session.graph.log_warning() {
                eprintln!("note: {w}");
            }
            shell(&mut session, &db)
        }
        Cmd::Serve {
            db,
            rules,
            listen,
            users,
            tls_cert,
            tls_key,
            insecure,
        } => {
            if let Some(addr) = listen {
                ambitdb::server::run(&ambitdb::server::Options {
                    data: db,
                    rules,
                    listen: addr,
                    users,
                    tls: tls_cert.zip(tls_key),
                    insecure,
                })?;
                return Ok(ExitCode::SUCCESS);
            }
            let session = Session::open(&db, rules.as_deref())?;
            serve(session)
        }
        Cmd::User { action } => {
            match action {
                UserAction::Add {
                    file,
                    name,
                    databases,
                } => {
                    let token = ambitdb::auth::add_user(&file, &name, &databases)?;
                    eprintln!(
                        "Added {name} to {}. Its token, shown only this once:",
                        file.display()
                    );
                    println!("{token}");
                    eprintln!("Use it as the password in a driver. A running server sees new users after a restart.");
                    Ok(ExitCode::SUCCESS)
                }
                UserAction::Remove { file, name } => {
                    ambitdb::auth::remove_user(&file, &name)?;
                    println!("Removed {name}. A running server stops accepting its token after a restart.");
                    Ok(ExitCode::SUCCESS)
                }
                UserAction::List { file } => {
                    for u in ambitdb::auth::Users::load(&file)?.users {
                        println!("{}  databases: {}", u.name, u.databases.join(", "));
                    }
                    Ok(ExitCode::SUCCESS)
                }
            }
        }
        Cmd::Tls { action } => match action {
            TlsAction::SelfSigned { out, hosts } => {
                ambitdb::tls::self_signed(&out, &hosts)?;
                println!(
                    "Wrote {0}/cert.pem and {0}/key.pem. Serve with --tls-cert {0}/cert.pem --tls-key {0}/key.pem; \
                     clients must trust {0}/cert.pem.",
                    out.display()
                );
                Ok(ExitCode::SUCCESS)
            }
        },
        Cmd::Query {
            db,
            text,
            rules,
            format,
        } => {
            let mut session = Session::open(&db, rules.as_deref())?;
            let started = Instant::now();
            match format {
                Format::Table => {
                    let mut t = TableSink::new(usize::MAX);
                    let outcome = session.execute(&text, &mut t)?;
                    t.print(&mut std::io::stdout().lock())
                        .map_err(|e| e.to_string())?;
                    if let Some(o) = outcome {
                        print_outcome(&o, started);
                    }
                }
                Format::Csv => {
                    let mut c = CsvSink::new(std::io::stdout().lock());
                    session.execute(&text, &mut c)?;
                    c.flush()?;
                }
                Format::Json => {
                    let mut c = Collect::default();
                    let outcome = session.execute(&text, &mut c)?.unwrap_or_default();
                    let cols: Vec<_> = c
                        .cols
                        .iter()
                        .map(|c| serde_json::json!({"name": c.name, "type": c.ty.name()}))
                        .collect();
                    let rows: Vec<Vec<serde_json::Value>> = c
                        .rows
                        .iter()
                        .map(|r| r.iter().map(Value::to_json).collect())
                        .collect();
                    println!(
                        "{}",
                        serde_json::json!({"columns": cols, "rows": rows, "note": outcome.note})
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Sync {
            db,
            current,
            day,
            dry_run,
        } => {
            let day = day
                .as_deref()
                .map(parse_date)
                .transpose()?
                .unwrap_or_else(today);
            let _lock = Lock::take(&db)?;
            let mut g = open_db(&db)?;
            let now = load_dir(&current)?;
            let changes = sync_changes(&g, &now, day)?;
            let summary = summarize(&changes);
            if dry_run {
                for c in &changes {
                    println!("{}", describe(c));
                }
                println!("Would record {summary} for {}.", format_date(day));
                return Ok(ExitCode::SUCCESS);
            }
            commit(&db, &mut g, &changes)?;
            println!(
                "Recorded {summary} for {}. {} changes wait in the log.",
                format_date(day),
                g.pending_changes()
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Apply { db, changes, day } => {
            let day = day
                .as_deref()
                .map(parse_date)
                .transpose()?
                .unwrap_or_else(today);
            let _lock = Lock::take(&db)?;
            let mut g = open_db(&db)?;
            let changes = read_change_file(&changes, day)?;
            commit(&db, &mut g, &changes)?;
            println!(
                "Recorded {}. {} changes wait in the log.",
                summarize(&changes),
                g.pending_changes()
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Compact { db } => {
            let _lock = Lock::take(&db)?;
            let g = open_db(&db)?;
            let pending = g.pending_changes();
            if pending == 0 {
                if g.log_warning().is_some() {
                    ambitdb::log::remove(&db)?;
                    println!("Removed an old change log that was already compacted.");
                } else {
                    println!("Nothing to compact: the change log is empty.");
                }
                return Ok(ExitCode::SUCCESS);
            }
            let started = Instant::now();
            ambitdb::format::write(&g.compacted(), &db)?;
            ambitdb::log::remove(&db)?;
            println!(
                "Folded {pending} changes into {} in {:.1} s.",
                db.display(),
                started.elapsed().as_secs_f64()
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Import { data, out } => {
            let started = Instant::now();
            let g = load_dir(&data)?;
            let loaded = started.elapsed();
            ambitdb::format::write(&g, &out)?;
            let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            eprintln!(
                "Wrote {} things and {} connections to {} ({:.1} MB). Read CSV {:.1} s, write {:.1} s.",
                g.node_count(),
                g.edge_count(),
                out.display(),
                size as f64 / 1e6,
                loaded.as_secs_f64(),
                (started.elapsed() - loaded).as_secs_f64()
            );
            if g.skipped_edges > 0 {
                eprintln!(
                    "note: skipped {} connections whose ends are not known things",
                    g.skipped_edges
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Stats { data } => {
            let g = open(&data)?;
            println!("{} things, {} connections", g.node_count(), g.edge_count());
            if g.pending_changes() > 0 {
                println!(
                    "{} changes in the change log (run compact to fold them in)",
                    g.pending_changes()
                );
            }
            if let Some(w) = g.log_warning() {
                println!("note: {w}");
            }
            if g.skipped_edges > 0 {
                println!(
                    "{} connections skipped because one end is not a known thing",
                    g.skipped_edges
                );
            }
            println!("\nThings by type:");
            print_counts((0..g.node_count() as NodeId).map(|n| g.type_name(n)));
            println!("\nConnections by kind:");
            print_counts((0..g.edge_count() as u32).map(|e| g.kind_name(e)));
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn setup(c: &Common) -> Result<(Graph, Vec<Rule>, Option<i32>), String> {
    let at = c.at.as_deref().map(parse_date).transpose()?;
    let g = open(&c.data)?;
    if let Some(w) = g.log_warning() {
        eprintln!("note: {w}");
    }
    if g.skipped_edges > 0 {
        eprintln!(
            "note: skipped {} connections whose ends are not known things",
            g.skipped_edges
        );
    }
    let mut rules = match &c.rules {
        Some(p) => load_rules(p, &g)?,
        None => vec![any_path(&g)],
    };
    if let Some(name) = &c.rule {
        rules.retain(|r| &r.name == name);
        if rules.is_empty() {
            return Err(format!("no rule is named '{name}'"));
        }
    }
    Ok((g, rules, at))
}

fn print_outcome(o: &Outcome, started: Instant) {
    let ms = started.elapsed().as_secs_f64() * 1e3;
    let rows = if o.rows == 1 {
        "1 row".to_string()
    } else {
        format!("{} rows", o.rows)
    };
    match &o.note {
        Some(n) => println!("({rows}, {ms:.1} ms) {n}"),
        None => println!("({rows}, {ms:.1} ms)"),
    }
}

/// The interactive prompt. With a terminal it has line editing and history; with piped input it
/// reads one query per line.
fn shell(session: &mut Session, db: &Path) -> Result<ExitCode, String> {
    use std::io::{BufRead, IsTerminal};
    let run = |session: &mut Session, line: &str| {
        let started = Instant::now();
        let mut t = TableSink::new(200);
        match session.execute(line, &mut t) {
            Ok(Some(o)) => {
                let _ = t.print(&mut std::io::stdout().lock());
                print_outcome(&o, started);
            }
            Ok(None) => {}
            Err(e) => println!("error: {e}"),
        }
    };
    let quit = |line: &str| matches!(line.trim(), "quit" | "exit" | "\\q");

    if !std::io::stdin().is_terminal() {
        for line in std::io::stdin().lock().lines() {
            let line = line.map_err(|e| e.to_string())?;
            if quit(&line) {
                break;
            }
            run(session, &line);
        }
        return Ok(ExitCode::SUCCESS);
    }

    println!(
        "AmbitDB {}: {} things, {} connections. Type help, or quit to leave.",
        db.display(),
        session.graph.node_count(),
        session.graph.edge_count()
    );
    let mut editor = rustyline::DefaultEditor::new().map_err(|e| e.to_string())?;
    loop {
        match editor.readline("ambitdb> ") {
            Ok(line) => {
                if !line.trim().is_empty() {
                    let _ = editor.add_history_entry(line.as_str());
                }
                if quit(&line) {
                    break;
                }
                run(session, &line);
            }
            Err(rustyline::error::ReadlineError::Interrupted) => continue,
            Err(rustyline::error::ReadlineError::Eof) => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The JSON-lines protocol on standard input and output (see `ambitdb::output`).
fn serve(mut session: Session) -> Result<ExitCode, String> {
    use std::io::BufRead;
    let mut out = JsonLinesSink {
        out: std::io::BufWriter::new(std::io::stdout().lock()),
    };
    let io = |e: std::io::Error| e.to_string();
    out.line(&serde_json::json!({
        "ambitdb": env!("CARGO_PKG_VERSION"),
        "protocol": 1,
        "things": session.graph.node_count(),
        "connections": session.graph.edge_count(),
        "warning": session.graph.log_warning(),
    }))?;
    out.out.flush().map_err(io)?;
    for line in std::io::stdin().lock().lines() {
        let line = line.map_err(io)?;
        let started = Instant::now();
        match session.execute(&line, &mut out) {
            Ok(o) => {
                let o = o.unwrap_or_default();
                out.line(&serde_json::json!({
                    "end": true,
                    "rows": o.rows,
                    "note": o.note,
                    "ms": (started.elapsed().as_secs_f64() * 1e6).round() / 1e3,
                }))?;
            }
            Err(e) => out.line(&serde_json::json!({ "error": e }))?,
        }
        out.out.flush().map_err(io)?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Opens a .ambit file for changing: a CSV folder cannot take a change log.
fn open_db(db: &Path) -> Result<Graph, String> {
    if db.is_dir() {
        return Err(format!(
            "{} is a folder; changes need a .ambit file (create one with import)",
            db.display()
        ));
    }
    let g = open(db)?;
    if let Some(w) = g.log_warning() {
        eprintln!("note: {w}");
    }
    Ok(g)
}

fn summarize(changes: &[Change]) -> String {
    let (mut add, mut connect, mut disconnect) = (0, 0, 0);
    for c in changes {
        match c {
            Change::Add { .. } => add += 1,
            Change::Connect { .. } => connect += 1,
            Change::Disconnect { .. } => disconnect += 1,
        }
    }
    format!("{add} new things, {connect} new connections, {disconnect} ended connections")
}

fn describe(c: &Change) -> String {
    match c {
        Change::Add { id, node_type, .. } => format!("add {id} ({node_type})"),
        Change::Connect { from, to, kind, .. } => format!("connect {from} -[{kind}]-> {to}"),
        Change::Disconnect { from, to, kind, .. } => format!("disconnect {from} -[{kind}]-> {to}"),
    }
}

/// Prints gained and lost changes with their path and causes. `src` is the start for
/// `diff --from`; for `diff --to` each change's own node is the start.
fn print_changes(g: &Graph, rules: &[Rule], d: &Diff, src: Option<NodeId>) {
    for (sign, list, total, word) in [
        ('+', &d.gained, d.gained_total, "started"),
        ('-', &d.lost, d.lost_total, "ended"),
    ] {
        for c in list {
            let via = if rules.len() > 1 {
                format!("  (rule: {})", rules[c.rule].name)
            } else {
                String::new()
            };
            println!("  {sign} {}{via}", g.name(c.node));
            println!("      {}", render_path(g, src.unwrap_or(c.node), &c.path));
            for &e in &c.causes {
                let day = if sign == '+' {
                    g.edge_start(e)
                } else {
                    g.edge_end(e)
                };
                println!(
                    "      cause: {} -[{}]-> {}, {word} {}",
                    g.name(g.edge_from(e)),
                    g.kind_name(e),
                    g.name(g.edge_to(e)),
                    format_date(day)
                );
            }
        }
        if total > list.len() {
            println!(
                "  ... and {} more (raise --limit to see them)",
                total - list.len()
            );
        }
    }
}

fn when(at: &Option<String>) -> String {
    at.as_ref().map(|d| format!(" on {d}")).unwrap_or_default()
}

struct Reached {
    node: NodeId,
    rules: Vec<String>,
    path: Option<Vec<Hop>>,
}

/// Runs every rule from one start and merges the results, keeping the first path found.
fn reach_all_rules(
    g: &Graph,
    rules: &[Rule],
    src: NodeId,
    at: Option<i32>,
    why: bool,
) -> Vec<Reached> {
    let mut walker = Walker::new();
    let mut out: Vec<Reached> = Vec::new();
    let mut index: HashMap<NodeId, usize> = HashMap::new();
    for rule in rules {
        for f in walker.run(g, rule, src, at, why) {
            match index.get(&f.node) {
                Some(&i) => out[i].rules.push(rule.name.clone()),
                None => {
                    index.insert(f.node, out.len());
                    out.push(Reached {
                        node: f.node,
                        rules: vec![rule.name.clone()],
                        path: f.path,
                    });
                }
            }
        }
    }
    out
}

fn write_pairs(
    g: &Graph,
    rules: &[Rule],
    at: Option<i32>,
    out: Option<&Path>,
    threads: usize,
) -> Result<(usize, usize), String> {
    let mut sink: Box<dyn Write> = match out {
        Some(p) => Box::new(
            std::fs::File::create(p).map_err(|e| format!("cannot write {}: {e}", p.display()))?,
        ),
        None => Box::new(std::io::stdout().lock()),
    };
    let mut sink = std::io::BufWriter::with_capacity(1 << 20, &mut sink);
    sink.write_all(b"start,end,rules\n")
        .map_err(|e| e.to_string())?;

    let starts = starting_points(g, rules);
    let mut pairs = 0usize;
    let mut failure: Option<String> = None;
    par_chunks(
        &starts,
        threads,
        |ends, chunk| {
            // Each chunk becomes ready-made CSV bytes, so threads also share the formatting work.
            let mut w = csv::WriterBuilder::new()
                .has_headers(false)
                .from_writer(Vec::new());
            let mut n = 0usize;
            let mut names = String::new();
            for &src in chunk {
                for (end, rule_ids) in ends.compute(g, rules, src, at) {
                    names.clear();
                    for (i, &ri) in rule_ids.iter().enumerate() {
                        if i > 0 {
                            names.push(';');
                        }
                        names.push_str(&rules[ri as usize].name);
                    }
                    w.write_record([g.key(src), g.key(end), names.as_str()])
                        .expect("writing to memory cannot fail");
                    n += 1;
                }
            }
            (n, w.into_inner().expect("writing to memory cannot fail"))
        },
        |(n, bytes)| {
            if failure.is_none() {
                if let Err(e) = sink.write_all(&bytes) {
                    failure = Some(e.to_string());
                }
            }
            pairs += n;
        },
    );
    if let Some(e) = failure {
        return Err(format!("cannot write pairs: {e}"));
    }
    sink.flush().map_err(|e| e.to_string())?;
    Ok((starts.len(), pairs))
}

/// Same walk as `write_pairs`, but only counts distinct (start, end) pairs.
fn count_pairs(g: &Graph, rules: &[Rule], at: Option<i32>, threads: usize) -> (usize, usize) {
    let starts = starting_points(g, rules);
    let mut pairs = 0usize;
    par_chunks(
        &starts,
        threads,
        |ends, chunk| {
            chunk
                .iter()
                .map(|&src| ends.compute(g, rules, src, at).count())
                .sum::<usize>()
        },
        |n| pairs += n,
    );
    (starts.len(), pairs)
}

fn print_counts<'a>(labels: impl Iterator<Item = &'a str>) {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for l in labels {
        *counts.entry(l).or_default() += 1;
    }
    let mut rows: Vec<_> = counts.into_iter().collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    for (label, n) in rows {
        println!("  {n:>10}  {label}");
    }
}
