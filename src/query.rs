//! The AmbitDB query language and a session that answers it.
//!
//! One query per line. Words can be in any case; names with spaces go in quotes.
//!
//! ```text
//! reach from "CI deploy key" [at 2026-11-10] [why] [rule NAME]
//! paths from key to db [at DAY] [rule NAME]
//! diff since 2026-11-10 [until DAY] [from X] [to Y] [limit N] [rule NAME]
//! pairs [count] [at DAY] [limit N] [rule NAME]
//! stats
//! top identities [by reach|depth] [type T] [at DAY] [rule R] [limit N]
//! top targets [type T] [at DAY] [rule R] [limit N]
//! exposure of X [by type|ATTR] [at DAY] [rule R]
//! chokepoints [TYPE] [to SELECTOR] [at DAY] [rule R] [limit N]
//! unused [KIND] [days N] [to SELECTOR] [at DAY] [rule R] [limit N]
//! find from SELECTOR to SELECTOR [at DAY] [rule R] [limit N] [why] [count]
//!     SELECTOR: a name or id, or [type T] [where COND [and COND ...]],
//!     COND: attr=value, attr!=value or attr~value (contains, any case); attr can be name or id
//! use rules "rules.toml"        -- or: use rules none
//! help
//! ```
//!
//! Every answer is a table: named, typed columns and rows. A [`Sink`] receives it, so the same
//! answer can be printed in the shell, written as CSV, or streamed to the JDBC driver.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::batch::{default_threads, par_chunks, starting_points, Ends};
use crate::diff::{diff_from, diff_to, Change};
use crate::graph::{open, EdgeId, Graph, NodeId};
use crate::hash::{FxHashMap, FxHashSet};
use crate::rules::{any_path, load_rules, Rule};
use crate::time::{format_date, parse_date};
use crate::walk::{render_path, Walker};

// ---------------------------------------------------------------- answers as tables

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColType {
    Text,
    Int,
    Date,
}

impl ColType {
    pub fn name(self) -> &'static str {
        match self {
            ColType::Text => "text",
            ColType::Int => "int",
            ColType::Date => "date",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Column {
    pub name: &'static str,
    pub ty: ColType,
}

const fn col(name: &'static str, ty: ColType) -> Column {
    Column { name, ty }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Text(String),
    Int(i64),
    /// A day number; written as YYYY-MM-DD.
    Date(i32),
    Null,
}

impl Value {
    fn text(s: impl Into<String>) -> Value {
        Value::Text(s.into())
    }

    /// The value as display text (empty for null).
    pub fn display(&self) -> String {
        match self {
            Value::Text(s) => s.clone(),
            Value::Int(n) => n.to_string(),
            Value::Date(d) => format_date(*d),
            Value::Null => String::new(),
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Value::Text(s) => serde_json::Value::String(s.clone()),
            Value::Int(n) => serde_json::Value::from(*n),
            Value::Date(d) => serde_json::Value::String(format_date(*d)),
            Value::Null => serde_json::Value::Null,
        }
    }
}

/// Receives one answer: the columns first, then each row.
pub trait Sink {
    fn columns(&mut self, cols: &[Column]) -> Result<(), String>;
    fn row(&mut self, row: Vec<Value>) -> Result<(), String>;
}

/// How an answer went: the row count and an optional one-line summary.
#[derive(Debug, Default)]
pub struct Outcome {
    pub rows: u64,
    pub note: Option<String>,
}

/// Collects an answer in memory. Used by tests and by the shell's table printer.
#[derive(Default)]
pub struct Collect {
    pub cols: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
}

impl Sink for Collect {
    fn columns(&mut self, cols: &[Column]) -> Result<(), String> {
        self.cols = cols.to_vec();
        Ok(())
    }
    fn row(&mut self, row: Vec<Value>) -> Result<(), String> {
        self.rows.push(row);
        Ok(())
    }
}

/// Counts rows as they pass through to another sink.
struct Counting<'a> {
    inner: &'a mut dyn Sink,
    rows: u64,
}

impl Sink for Counting<'_> {
    fn columns(&mut self, cols: &[Column]) -> Result<(), String> {
        self.inner.columns(cols)
    }
    fn row(&mut self, row: Vec<Value>) -> Result<(), String> {
        self.rows += 1;
        self.inner.row(row)
    }
}

// ---------------------------------------------------------------- parsing

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Query {
    Reach {
        from: String,
        at: Option<i32>,
        why: bool,
        rule: Option<String>,
    },
    Paths {
        from: String,
        to: String,
        at: Option<i32>,
        rule: Option<String>,
    },
    Diff {
        since: i32,
        until: Option<i32>,
        from: Option<String>,
        to: Option<String>,
        limit: Option<usize>,
        rule: Option<String>,
    },
    Pairs {
        count: bool,
        at: Option<i32>,
        limit: Option<usize>,
        rule: Option<String>,
    },
    /// The things of one type, or the connections of one kind, for browsing.
    List {
        connections: bool,
        label: String,
        at: Option<i32>,
        limit: Option<usize>,
    },
    /// A ranking over every starting identity: by how much each reaches, or how long its longest
    /// shortest path is (`identities`); or of every reached thing by how many identities reach it
    /// (`targets`).
    Top {
        targets: bool,
        by_depth: bool,
        node_type: Option<String>,
        at: Option<i32>,
        rule: Option<String>,
        limit: Option<usize>,
    },
    /// The things in the middle of paths whose removal cuts the most access.
    Chokepoints {
        node_type: Option<String>,
        to: Selector,
        at: Option<i32>,
        rule: Option<String>,
        limit: Option<usize>,
    },
    /// Connections not used for `days` days, ranked by the access lost if each were removed.
    Unused {
        kind: Option<String>,
        days: u32,
        to: Selector,
        at: Option<i32>,
        rule: Option<String>,
        limit: Option<usize>,
    },
    /// Every (start, end) pair where the start matches one selector and the end the other.
    Find {
        from: Selector,
        to: Selector,
        at: Option<i32>,
        rule: Option<String>,
        limit: Option<usize>,
        why: bool,
        count: bool,
    },
    /// How many identities can reach one thing, in total and grouped by type or an attribute.
    Exposure {
        of: String,
        by: Option<String>,
        at: Option<i32>,
        rule: Option<String>,
    },
    Stats,
    UseRules(Option<String>),
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    Quoted(String),
}

impl Token {
    fn text(&self) -> &str {
        match self {
            Token::Word(s) | Token::Quoted(s) => s,
        }
    }
    /// The token as a keyword, if it is an unquoted word.
    fn keyword(&self) -> Option<String> {
        match self {
            Token::Word(s) => Some(s.to_ascii_lowercase()),
            Token::Quoted(_) => None,
        }
    }
}

fn tokenize(line: &str) -> Result<Vec<Token>, String> {
    let mut out = Vec::new();
    let mut chars = line.char_indices().peekable();
    while let Some(&(i, c)) = chars.peek() {
        if c.is_whitespace() || c == ';' {
            chars.next();
        } else if line[i..].starts_with("--") {
            break; // a comment runs to the end of the line
        } else if c == '"' || c == '\'' {
            chars.next();
            let mut s = String::new();
            loop {
                match chars.next() {
                    None => return Err(format!("a quote ({c}) is not closed")),
                    Some((_, ch)) if ch == c => {
                        // A doubled quote inside quotes stands for the quote itself.
                        if chars.peek().map(|&(_, n)| n) == Some(c) {
                            chars.next();
                            s.push(c);
                        } else {
                            break;
                        }
                    }
                    Some((_, ch)) => s.push(ch),
                }
            }
            out.push(Token::Quoted(s));
        } else {
            let mut s = String::new();
            while let Some(&(_, ch)) = chars.peek() {
                if ch.is_whitespace() || ch == '"' || ch == '\'' || ch == ';' {
                    break;
                }
                s.push(ch);
                chars.next();
            }
            out.push(Token::Word(s));
        }
    }
    Ok(out)
}

/// Parses one line. Returns `None` for an empty line or a comment.
pub fn parse(line: &str) -> Result<Option<Query>, String> {
    let tokens = tokenize(line)?;
    let Some(first) = tokens.first() else {
        return Ok(None);
    };
    let command = first
        .keyword()
        .ok_or("a query starts with a command, such as reach or diff")?;
    let rest = &tokens[1..];

    if command == "use" {
        return match rest {
            [w, value] if w.keyword().as_deref() == Some("rules") => {
                let none = value.keyword().as_deref() == Some("none");
                Ok(Some(Query::UseRules(
                    (!none).then(|| value.text().to_string()),
                )))
            }
            _ => Err("write: use rules \"path/to/rules.toml\"   or   use rules none".into()),
        };
    }

    if command == "find" {
        return parse_find(rest).map(Some);
    }

    if command == "chokepoints" {
        return parse_chokepoints(rest).map(Some);
    }

    if command == "unused" {
        return parse_unused(rest).map(Some);
    }

    if command == "top" {
        let usage = "write: top identities [by reach|depth] ...   or   top targets ...";
        let [what, more @ ..] = rest else {
            return Err(usage.into());
        };
        let targets = match what.keyword().as_deref() {
            Some("identities") => false,
            Some("targets") => true,
            _ => return Err(usage.into()),
        };
        let allowed: &[&str] = if targets {
            &["type", "at", "rule", "limit"]
        } else {
            &["by", "type", "at", "rule", "limit"]
        };
        let c = clauses(
            if targets {
                "top targets"
            } else {
                "top identities"
            },
            more,
            allowed,
        )?;
        let by_depth = match c
            .get("by")
            .cloned()
            .flatten()
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            None | Some("reach") => false,
            Some("depth") => true,
            Some(other) => return Err(format!("rank by reach or depth, not '{other}'")),
        };
        let at = c
            .get("at")
            .cloned()
            .flatten()
            .map(|d| parse_date(&d))
            .transpose()?;
        let limit = c
            .get("limit")
            .cloned()
            .flatten()
            .map(|n| {
                n.parse::<usize>()
                    .map_err(|_| format!("limit must be a whole number, not '{n}'"))
            })
            .transpose()?;
        return Ok(Some(Query::Top {
            targets,
            by_depth,
            node_type: c.get("type").cloned().flatten(),
            at,
            rule: c.get("rule").cloned().flatten(),
            limit,
        }));
    }

    if command == "list" {
        let usage = "write: list things TYPE   or   list connections KIND";
        let [what, label, more @ ..] = rest else {
            return Err(usage.into());
        };
        let connections = match what.keyword().as_deref() {
            Some("things") => false,
            Some("connections") => true,
            _ => return Err(usage.into()),
        };
        let allowed: &[&str] = if connections {
            &["at", "limit"]
        } else {
            &["limit"]
        };
        let c = clauses("list", more, allowed)?;
        let at = c
            .get("at")
            .cloned()
            .flatten()
            .map(|d| parse_date(&d))
            .transpose()?;
        let limit = c
            .get("limit")
            .cloned()
            .flatten()
            .map(|n| {
                n.parse::<usize>()
                    .map_err(|_| format!("limit must be a whole number, not '{n}'"))
            })
            .transpose()?;
        return Ok(Some(Query::List {
            connections,
            label: label.text().to_string(),
            at,
            limit,
        }));
    }

    if command == "exposure" {
        let c = clauses("exposure", rest, &["of", "by", "at", "rule"])?;
        let of = c
            .get("of")
            .cloned()
            .flatten()
            .ok_or("exposure needs 'of', for example: exposure of db")?;
        return Ok(Some(Query::Exposure {
            of,
            by: c.get("by").cloned().flatten(),
            at: c
                .get("at")
                .cloned()
                .flatten()
                .map(|d| parse_date(&d))
                .transpose()?,
            rule: c.get("rule").cloned().flatten(),
        }));
    }

    let allowed: &[&str] = match command.as_str() {
        "reach" => &["from", "at", "why", "rule"],
        "paths" => &["from", "to", "at", "rule"],
        "diff" => &["since", "until", "from", "to", "limit", "rule"],
        "pairs" => &["count", "at", "limit", "rule"],
        "stats" | "help" => &[],
        other => return Err(format!("unknown command '{other}'. Try: help")),
    };
    let c = clauses(&command, rest, allowed)?;

    let need = |name: &str| -> Result<String, String> {
        c.get(name)
            .cloned()
            .flatten()
            .ok_or_else(|| format!("{command} needs '{name}'. Try: help"))
    };
    let day = |name: &str| -> Result<Option<i32>, String> {
        c.get(name)
            .cloned()
            .flatten()
            .map(|d| parse_date(&d))
            .transpose()
    };
    let limit = || -> Result<Option<usize>, String> {
        c.get("limit")
            .cloned()
            .flatten()
            .map(|n| {
                n.parse::<usize>()
                    .map_err(|_| format!("limit must be a whole number, not '{n}'"))
            })
            .transpose()
    };
    let rule = c.get("rule").cloned().flatten();

    Ok(Some(match command.as_str() {
        "reach" => Query::Reach {
            from: need("from")?,
            at: day("at")?,
            why: c.contains_key("why"),
            rule,
        },
        "paths" => Query::Paths {
            from: need("from")?,
            to: need("to")?,
            at: day("at")?,
            rule,
        },
        "diff" => {
            let q = Query::Diff {
                since: day("since")?.ok_or("diff needs 'since'. Try: help")?,
                until: day("until")?,
                from: c.get("from").cloned().flatten(),
                to: c.get("to").cloned().flatten(),
                limit: limit()?,
                rule,
            };
            if let Query::Diff {
                from: None,
                to: None,
                ..
            } = q
            {
                return Err("diff needs 'from', 'to', or both".into());
            }
            q
        }
        "pairs" => Query::Pairs {
            count: c.contains_key("count"),
            at: day("at")?,
            limit: limit()?,
            rule,
        },
        "stats" => Query::Stats,
        _ => Query::Help,
    }))
}

/// Reads `keyword value` pairs and bare flags in any order.
/// Which things one end of a `find` means.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Selector {
    /// One thing, by id or name.
    pub thing: Option<String>,
    pub node_type: Option<String>,
    pub conds: Vec<Cond>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cond {
    pub attr: String,
    pub op: CondOp,
    pub value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CondOp {
    Equals,
    NotEquals,
    /// The value appears in the text, ignoring case.
    Contains,
}

impl Selector {
    fn describe(&self) -> String {
        if let Some(t) = &self.thing {
            return format!("\"{t}\"");
        }
        let mut parts = Vec::new();
        if let Some(t) = &self.node_type {
            parts.push(format!("type {t}"));
        }
        for c in &self.conds {
            let op = match c.op {
                CondOp::Equals => "=",
                CondOp::NotEquals => "!=",
                CondOp::Contains => "~",
            };
            parts.push(format!("{}{op}{}", c.attr, c.value));
        }
        if parts.is_empty() {
            "anything".into()
        } else {
            parts.join(" ")
        }
    }

    /// Whether thing `n` matches. `one` is the thing named by `thing`, looked up once.
    fn matches(&self, g: &Graph, n: NodeId, one: Option<NodeId>) -> bool {
        if let Some(t) = one {
            return n == t;
        }
        if let Some(t) = &self.node_type {
            if g.type_name(n) != t {
                return false;
            }
        }
        self.conds.iter().all(|c| {
            let value = match c.attr.as_str() {
                "name" => Some(g.name(n)),
                "id" => Some(g.key(n)),
                a => g.attrs.get(a).and_then(|id| g.node_attr(n, id)),
            };
            match c.op {
                CondOp::Equals => value == Some(c.value.as_str()),
                CondOp::NotEquals => value != Some(c.value.as_str()),
                CondOp::Contains => {
                    value.is_some_and(|v| v.to_lowercase().contains(&c.value.to_lowercase()))
                }
            }
        })
    }
}

/// `find from SELECTOR to SELECTOR [at DAY] [rule R] [limit N] [why] [count]`.
fn parse_find(tokens: &[Token]) -> Result<Query, String> {
    const CLAUSES: [&str; 5] = ["at", "rule", "limit", "why", "count"];
    let usage = "write: find from SELECTOR to SELECTOR, for example: find from type key where vendor=aws to type database";
    let is = |t: &Token, w: &str| t.keyword().as_deref() == Some(w);
    if tokens.first().is_none_or(|t| !is(t, "from")) {
        return Err(usage.into());
    }
    let to_at = tokens.iter().position(|t| is(t, "to")).ok_or(usage)?;
    let clauses_at = tokens[to_at + 1..]
        .iter()
        .position(|t| t.keyword().is_some_and(|k| CLAUSES.contains(&k.as_str())))
        .map_or(tokens.len(), |i| to_at + 1 + i);
    let from = parse_selector(&tokens[1..to_at])?;
    let to = parse_selector(&tokens[to_at + 1..clauses_at])?;
    let c = clauses("find", &tokens[clauses_at..], &CLAUSES)?;
    Ok(Query::Find {
        from,
        to,
        at: c
            .get("at")
            .cloned()
            .flatten()
            .map(|d| parse_date(&d))
            .transpose()?,
        rule: c.get("rule").cloned().flatten(),
        limit: c
            .get("limit")
            .cloned()
            .flatten()
            .map(|n| {
                n.parse::<usize>()
                    .map_err(|_| format!("limit must be a whole number, not '{n}'"))
            })
            .transpose()?,
        why: c.contains_key("why"),
        count: c.contains_key("count"),
    })
}

type Clauses = std::collections::HashMap<String, Option<String>>;

/// `COMMAND [WORD] [to SELECTOR] CLAUSES...`: an optional leading word (a type or a kind), an
/// optional target selector, then `keyword value` clauses.
fn parse_word_to(
    command: &str,
    tokens: &[Token],
    allowed: &[&str],
) -> Result<(Option<String>, Selector, Clauses), String> {
    let is_clause = |t: &Token| t.keyword().is_some_and(|k| allowed.contains(&k.as_str()));
    let is_to = |t: &Token| t.keyword().as_deref() == Some("to");
    // `to SELECTOR` may come anywhere; it runs until the next clause keyword.
    let mut rest: Vec<Token> = tokens.to_vec();
    let mut to = Selector::default();
    if let Some(i) = rest.iter().position(is_to) {
        let end = rest[i + 1..]
            .iter()
            .position(is_clause)
            .map_or(rest.len(), |j| i + 1 + j);
        if end == i + 1 {
            return Err("'to' needs a thing or a selector, for example: to type database".into());
        }
        to = parse_selector(&rest[i + 1..end])?;
        rest.drain(i..end);
    }
    let mut word = None;
    if rest.first().is_some_and(|t| !is_clause(t)) {
        word = Some(rest.remove(0).text().to_string());
    }
    Ok((word, to, clauses(command, &rest, allowed)?))
}

fn clause_at(c: &Clauses) -> Result<Option<i32>, String> {
    c.get("at")
        .cloned()
        .flatten()
        .map(|d| parse_date(&d))
        .transpose()
}

fn clause_number<T: std::str::FromStr>(c: &Clauses, name: &str) -> Result<Option<T>, String> {
    c.get(name)
        .cloned()
        .flatten()
        .map(|n| {
            n.parse::<T>()
                .map_err(|_| format!("{name} must be a whole number, not '{n}'"))
        })
        .transpose()
}

/// `chokepoints [TYPE] [to SELECTOR] [at DAY] [rule R] [limit N]`.
fn parse_chokepoints(tokens: &[Token]) -> Result<Query, String> {
    let (node_type, to, c) = parse_word_to("chokepoints", tokens, &["at", "rule", "limit"])?;
    Ok(Query::Chokepoints {
        node_type,
        to,
        at: clause_at(&c)?,
        rule: c.get("rule").cloned().flatten(),
        limit: clause_number(&c, "limit")?,
    })
}

/// `unused [KIND] [days N] [to SELECTOR] [at DAY] [rule R] [limit N]`.
fn parse_unused(tokens: &[Token]) -> Result<Query, String> {
    let (kind, to, c) = parse_word_to("unused", tokens, &["days", "at", "rule", "limit"])?;
    Ok(Query::Unused {
        kind,
        days: clause_number(&c, "days")?.unwrap_or(90),
        to,
        at: clause_at(&c)?,
        rule: c.get("rule").cloned().flatten(),
        limit: clause_number(&c, "limit")?,
    })
}

/// A name or id; or `[type T] [where COND [and COND ...]]`; or nothing, meaning anything.
fn parse_selector(tokens: &[Token]) -> Result<Selector, String> {
    let mut sel = Selector::default();
    let first_is_word = |w: &str| tokens.first().and_then(Token::keyword).as_deref() == Some(w);
    if tokens.len() == 1 && !first_is_word("type") && !first_is_word("where") {
        sel.thing = Some(tokens[0].text().to_string());
        return Ok(sel);
    }
    let mut i = 0;
    let mut in_where = false;
    while i < tokens.len() {
        let t = &tokens[i];
        match t.keyword().as_deref() {
            Some("type") if !in_where || sel.node_type.is_none() => {
                let v = tokens.get(i + 1).ok_or("'type' needs a type after it")?;
                sel.node_type = Some(v.text().to_string());
                i += 2;
            }
            Some("where") => {
                in_where = true;
                i += 1;
            }
            Some("and") if in_where => i += 1,
            _ if in_where => {
                // attr=value, attr!=value or attr~value; the value may be a separate quoted token.
                let text = t.text();
                let (pos, op, len) = [("!=", CondOp::NotEquals), ("=", CondOp::Equals), ("~", CondOp::Contains)]
                    .iter()
                    .find_map(|(sym, op)| text.find(sym).map(|p| (p, *op, sym.len())))
                    .ok_or_else(|| format!("'{text}' is not a condition; write attr=value, attr!=value or attr~value"))?;
                let attr = text[..pos].trim().to_string();
                let mut value = text[pos + len..].to_string();
                if value.is_empty() {
                    value = tokens.get(i + 1).ok_or_else(|| format!("'{text}' needs a value"))?.text().to_string();
                    i += 1;
                }
                if attr.is_empty() {
                    return Err(format!("'{text}' needs an attribute before the {}", &text[pos..pos + len]));
                }
                sel.conds.push(Cond { attr, op, value });
                i += 1;
            }
            _ => {
                return Err(format!(
                    "'{}' is not understood here; one end of find is a name, or type T and where conditions",
                    t.text()
                ))
            }
        }
    }
    Ok(sel)
}

fn clauses(
    command: &str,
    tokens: &[Token],
    allowed: &[&str],
) -> Result<std::collections::HashMap<String, Option<String>>, String> {
    const FLAGS: &[&str] = &["why", "count"];
    let mut out = std::collections::HashMap::new();
    let mut i = 0;
    while i < tokens.len() {
        let word = tokens[i]
            .keyword()
            .filter(|w| allowed.contains(&w.as_str()));
        let Some(word) = word else {
            let hint = if allowed.is_empty() {
                "nothing".to_string()
            } else {
                allowed.join(", ")
            };
            return Err(format!(
                "'{}' is not understood here; after {command} comes {hint}",
                tokens[i].text()
            ));
        };
        if out.contains_key(&word) {
            return Err(format!("'{word}' appears twice"));
        }
        if FLAGS.contains(&word.as_str()) {
            out.insert(word, None);
            i += 1;
        } else {
            let value = tokens
                .get(i + 1)
                .ok_or_else(|| format!("'{word}' needs a value after it"))?;
            out.insert(word, Some(value.text().to_string()));
            i += 2;
        }
    }
    Ok(out)
}

pub const HELP: &[(&str, &str)] = &[
    (
        "unused [KIND] [days N] [to SELECTOR] [at DAY]",
        "Connections not used for N days (default 90), ranked by the access lost if each is removed.",
    ),
    (
        "chokepoints [TYPE] [to SELECTOR] [limit N]",
        "The groups, roles and other things in the middle whose removal cuts the most access.",
    ),
    (
        "exposure of X [by type|ATTR] [at DAY]",
        "How many identities can reach X, as a count and a share, grouped by type or an attribute.",
    ),
    (
        "find from SELECTOR to SELECTOR [why] [count] [limit N]",
        "Every path between two groups of things. SELECTOR: a name, or type T where attr=v / attr~v.",
    ),
    (
        "top identities [by reach|depth] [type T] [limit N]",
        "Identities ranked by how much they reach, or by their longest path.",
    ),
    (
        "top targets [type T] [at DAY] [limit N]",
        "Things ranked by how many identities can reach them: the most exposed.",
    ),
    (
        "list things TYPE [limit N]",
        "The things of one type, with their attributes.",
    ),
    (
        "list connections KIND [at DAY] [limit N]",
        "The connections of one kind, with their days.",
    ),
    (
        "reach from X [at DAY] [why] [rule R]",
        "Everything X can reach. why adds one path to each.",
    ),
    (
        "paths from X to Y [at DAY] [rule R]",
        "One shortest path from X to Y, one row per step.",
    ),
    (
        "diff since DAY [until DAY] from X",
        "What X gained and lost access to, with causes.",
    ),
    (
        "diff since DAY [until DAY] to Y [limit N]",
        "Which things gained or lost a path to Y.",
    ),
    (
        "pairs [count] [at DAY] [limit N] [rule R]",
        "Every (start, end) pair the rules allow.",
    ),
    (
        "stats",
        "Counts of things and connections by type and kind.",
    ),
    (
        "use rules \"FILE\" | use rules none",
        "Rules for the queries that follow.",
    ),
    ("help", "This list."),
];

// ---------------------------------------------------------------- the session

/// An open database plus the rules in use. Keeps the file open between queries.
///
/// The graph sits behind an [`Arc`], so many sessions (one per network connection) can share
/// one open database.
pub struct Session {
    pub graph: Arc<Graph>,
    pub rules: Vec<Rule>,
    pub rules_path: Option<PathBuf>,
}

impl Session {
    pub fn open(db: &Path, rules: Option<&Path>) -> Result<Session, String> {
        Session::with_graph(Arc::new(open(db)?), rules)
    }

    /// A session on a database that is already open, possibly shared with other sessions.
    pub fn with_graph(graph: Arc<Graph>, rules: Option<&Path>) -> Result<Session, String> {
        let mut s = Session {
            rules: vec![any_path(&graph)],
            graph,
            rules_path: None,
        };
        if let Some(p) = rules {
            s.use_rules(Some(p))?;
        }
        Ok(s)
    }

    fn use_rules(&mut self, path: Option<&Path>) -> Result<(), String> {
        match path {
            Some(p) => {
                self.rules = load_rules(p, &self.graph)?;
                self.rules_path = Some(p.to_path_buf());
            }
            None => {
                self.rules = vec![any_path(&self.graph)];
                self.rules_path = None;
            }
        }
        Ok(())
    }

    /// The rules a query uses: all of them, or the one it names.
    fn pick(&self, rule: &Option<String>) -> Result<Vec<Rule>, String> {
        match rule {
            None => Ok(self.rules.clone()),
            Some(name) => {
                let r: Vec<Rule> = self
                    .rules
                    .iter()
                    .filter(|r| &r.name == name)
                    .cloned()
                    .collect();
                if r.is_empty() {
                    let names: Vec<&str> = self.rules.iter().map(|r| r.name.as_str()).collect();
                    return Err(format!(
                        "no rule is named '{name}'; the rules in use are: {}",
                        names.join(", ")
                    ));
                }
                Ok(r)
            }
        }
    }

    /// Parses and runs one line. An empty line or comment returns `Ok(None)` and sends nothing.
    pub fn execute(&mut self, line: &str, sink: &mut dyn Sink) -> Result<Option<Outcome>, String> {
        let Some(q) = parse(line)? else {
            return Ok(None);
        };
        let mut counting = Counting {
            inner: sink,
            rows: 0,
        };
        let note = self.run(q, &mut counting)?;
        Ok(Some(Outcome {
            rows: counting.rows,
            note,
        }))
    }

    fn run(&mut self, q: Query, sink: &mut dyn Sink) -> Result<Option<String>, String> {
        use ColType::*;
        if let Query::UseRules(path) = &q {
            self.use_rules(path.as_deref().map(Path::new))?;
        }
        let g = &self.graph;
        match q {
            Query::Help => {
                sink.columns(&[col("query", Text), col("what it does", Text)])?;
                for (q, what) in HELP {
                    sink.row(vec![Value::text(*q), Value::text(*what)])?;
                }
                Ok(None)
            }
            Query::UseRules(_) => {
                sink.columns(&[col("rule", Text), col("starts", Int)])?;
                let starts: Vec<usize> = self
                    .rules
                    .iter()
                    .map(|r| {
                        (0..self.graph.node_count() as NodeId)
                            .filter(|&n| r.start.ok(&self.graph, n))
                            .count()
                    })
                    .collect();
                for (r, n) in self.rules.iter().zip(starts) {
                    sink.row(vec![Value::text(&r.name), Value::Int(n as i64)])?;
                }
                Ok(Some(match &self.rules_path {
                    Some(p) => format!("using {} rules from {}", self.rules.len(), p.display()),
                    None => "using no rule file: any connection can be followed forward".into(),
                }))
            }
            Query::Exposure { of, by, at, rule } => {
                let rules = self.pick(&rule)?;
                let dst = g.find(&of)?;
                let by = by.unwrap_or_else(|| "type".into());
                let group = |n: NodeId| -> String {
                    let v = match by.as_str() {
                        "type" => Some(g.type_name(n)),
                        "name" => Some(g.name(n)),
                        a => g.attrs.get(a).and_then(|id| g.node_attr(n, id)),
                    };
                    v.unwrap_or("(none)").to_string()
                };
                // Everyone who could start a path, and everyone whose path reaches `dst`: one walk
                // backward from `dst` per rule instead of a walk forward from every identity.
                let starts = starting_points(g, &rules);
                let mut walker = crate::walk::Walker::new();
                let mut reaching: crate::hash::FxHashSet<NodeId> = Default::default();
                for r in &rules {
                    reaching.extend(walker.run_reverse(g, r, dst, at));
                }
                let mut totals: std::collections::BTreeMap<String, (i64, i64)> = Default::default();
                for &s in &starts {
                    totals.entry(group(s)).or_default().1 += 1;
                }
                for &s in &reaching {
                    totals.entry(group(s)).or_default().0 += 1;
                }
                let mut rows: Vec<(String, i64, i64)> = totals
                    .into_iter()
                    .filter(|(_, (n, _))| *n > 0)
                    .map(|(k, (n, of))| (k, n, of))
                    .collect();
                rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                let pct = |n: i64, of: i64| {
                    if of == 0 {
                        "-".to_string()
                    } else {
                        format!("{:.1}%", n as f64 * 100.0 / of as f64)
                    }
                };
                sink.columns(&[
                    col("group", Text),
                    col("identities", Int),
                    col("of all", Int),
                    col("share", Text),
                ])?;
                for (k, n, of) in &rows {
                    sink.row(vec![
                        Value::Text(k.clone()),
                        Value::Int(*n),
                        Value::Int(*of),
                        Value::Text(pct(*n, *of)),
                    ])?;
                }
                Ok(Some(format!(
                    "{} of {} identities ({}) can reach {}, grouped by {by}{}",
                    reaching.len(),
                    starts.len(),
                    pct(reaching.len() as i64, starts.len() as i64),
                    g.name(dst),
                    on(at)
                )))
            }
            Query::Chokepoints {
                node_type,
                to,
                at,
                rule,
                limit,
            } => {
                let rules = self.pick(&rule)?;
                let to_one = to.thing.as_deref().map(|t| g.find(t)).transpose()?;
                for t in [&node_type, &to.node_type].into_iter().flatten() {
                    check_type(g, t)?;
                }
                let starts = starting_points(g, &rules);
                let wanted = |e: NodeId| to.matches(g, e, to_one);
                let keep = |m: NodeId| node_type.as_deref().is_none_or(|t| g.type_name(m) == t);
                // The things in the middle of a path: not its start, and not its end.
                let r = rank_removals(
                    g,
                    &rules,
                    &starts,
                    at,
                    &wanted,
                    |path, s, t, out: &mut Vec<NodeId>| {
                        out.extend(
                            path.iter()
                                .map(|h| h.arrives_at(g))
                                .filter(|&m| m != s && m != t && keep(m)),
                        )
                    },
                    |ends, m| ends.block(m),
                    |m, end| end != m,
                    |a, b| g.key(*a).cmp(g.key(*b)),
                    limit.unwrap_or(20),
                );
                sink.columns(&[
                    col("id", Text),
                    col("name", Text),
                    col("type", Text),
                    col("access lost", Int),
                    col("identities", Int),
                ])?;
                for &(n, cut, who) in &r.ranked {
                    sink.row(vec![
                        Value::text(g.key(n)),
                        Value::text(g.name(n)),
                        Value::text(g.type_name(n)),
                        Value::Int(cut),
                        Value::Int(who),
                    ])?;
                }
                Ok(Some(format!(
                    "{} {} in the middle of access to {}; ranked by the access lost if each one is removed{}{}",
                    r.candidates,
                    if r.candidates == 1 { "thing sits" } else { "things sit" },
                    to.describe(),
                    on(at),
                    r.caveat()
                )))
            }
            Query::Unused {
                kind,
                days,
                to,
                at,
                rule,
                limit,
            } => {
                let rules = self.pick(&rule)?;
                let to_one = to.thing.as_deref().map(|t| g.find(t)).transpose()?;
                if let Some(t) = &to.node_type {
                    check_type(g, t)?;
                }
                let kind_id = match &kind {
                    None => None,
                    Some(k) => Some(g.kinds.get(k).ok_or_else(|| {
                        format!(
                            "connection kind '{k}' not found; the kinds are: {}",
                            g.kinds.names().join(", ")
                        )
                    })?),
                };
                let last_used = g.attrs.get("last_used").ok_or(
                    "no connection has a last_used date; add a last_used column (YYYY-MM-DD or never) to edges.csv",
                )?;
                let day = at.unwrap_or_else(crate::time::today);
                let cutoff = day - days as i32;
                // Every alive connection not used since the cutoff, with its last use (None: never).
                let mut idle: FxHashMap<EdgeId, Option<i32>> = Default::default();
                for e in 0..g.edge_count() as EdgeId {
                    if !crate::walk::alive(g, e, at) || kind_id.is_some_and(|k| g.edge_kind(e) != k)
                    {
                        continue;
                    }
                    let last = match g.edge_attr(e, last_used) {
                        None | Some("") => continue, // not tracked
                        Some(v) if v.eq_ignore_ascii_case("never") => None,
                        Some(v) => Some(parse_date(v).map_err(|err| {
                            format!(
                                "last_used of {} -> {}: {err}",
                                g.key(g.edge_from(e)),
                                g.key(g.edge_to(e))
                            )
                        })?),
                    };
                    if last.is_none_or(|d| d < cutoff) {
                        idle.insert(e, last);
                    }
                }
                let starts = starting_points(g, &rules);
                let wanted = |e: NodeId| to.matches(g, e, to_one);
                let r = rank_removals(
                    g,
                    &rules,
                    &starts,
                    at,
                    &wanted,
                    |path, _, _, out: &mut Vec<EdgeId>| {
                        out.extend(path.iter().map(|h| h.edge).filter(|e| idle.contains_key(e)))
                    },
                    |ends, e| ends.block_edge(e),
                    |_, _| true,
                    |a, b| {
                        let k = |e: EdgeId| {
                            (g.key(g.edge_from(e)), g.key(g.edge_to(e)), g.kind_name(e))
                        };
                        k(*a).cmp(&k(*b))
                    },
                    limit.unwrap_or(20),
                );
                sink.columns(&[
                    col("from", Text),
                    col("from name", Text),
                    col("kind", Text),
                    col("to", Text),
                    col("to name", Text),
                    col("last used", Text),
                    col("idle days", Int),
                    col("access lost", Int),
                    col("identities", Int),
                ])?;
                for &(e, cut, who) in &r.ranked {
                    let (f, t) = (g.edge_from(e), g.edge_to(e));
                    let last = idle[&e];
                    sink.row(vec![
                        Value::text(g.key(f)),
                        Value::text(g.name(f)),
                        Value::text(g.kind_name(e)),
                        Value::text(g.key(t)),
                        Value::text(g.name(t)),
                        Value::text(last.map_or("never".to_string(), format_date)),
                        last.map_or(Value::Null, |d| Value::Int((day - d) as i64)),
                        Value::Int(cut),
                        Value::Int(who),
                    ])?;
                }
                Ok(Some(format!(
                    "{} {} unused for {days} days before {}; {} of them {} access to {}; ranked by the access lost if each one is removed{}",
                    idle.len(),
                    if idle.len() == 1 { "connection" } else { "connections" },
                    format_date(day),
                    r.candidates,
                    if r.candidates == 1 { "gives" } else { "give" },
                    to.describe(),
                    r.caveat()
                )))
            }
            Query::Find {
                from,
                to,
                at,
                rule,
                limit,
                why,
                count,
            } => {
                let rules = self.pick(&rule)?;
                let limit = limit.unwrap_or(1000);
                let one = |sel: &Selector| sel.thing.as_deref().map(|t| g.find(t)).transpose();
                let (from_one, to_one) = (one(&from)?, one(&to)?);
                for sel in [&from, &to] {
                    if let Some(t) = &sel.node_type {
                        if g.types.get(t).is_none() {
                            return Err(format!(
                                "type '{t}' not found; the types are: {}",
                                g.types.names().join(", ")
                            ));
                        }
                    }
                }
                let starts: Vec<NodeId> = match from_one {
                    Some(n) => vec![n],
                    None => starting_points(g, &rules)
                        .into_iter()
                        .filter(|&n| from.matches(g, n, None))
                        .collect(),
                };

                // One row per (start, end): fewest connections, the rules that reach it, and with
                // `why` one shortest path.
                type Hit = (NodeId, NodeId, u32, Vec<u16>, Option<Vec<crate::walk::Hop>>);
                let mut hits: Vec<Hit> = Vec::new();
                par_chunks(
                    &starts,
                    default_threads(),
                    |ends, chunk| {
                        let mut out: Vec<Hit> = Vec::new();
                        for &s in chunk {
                            if !why {
                                let found: Vec<(NodeId, Vec<u16>)> = ends
                                    .compute(g, &rules, s, at)
                                    .filter(|&(e, _)| to.matches(g, e, to_one))
                                    .map(|(e, r)| (e, r.to_vec()))
                                    .collect();
                                out.extend(
                                    found
                                        .into_iter()
                                        .map(|(e, r)| (s, e, ends.hops(e), r, None)),
                                );
                                continue;
                            }
                            let mut best: crate::hash::FxHashMap<NodeId, usize> =
                                Default::default();
                            for (ri, r) in rules.iter().enumerate() {
                                for f in ends.walker().run(g, r, s, at, true) {
                                    if !to.matches(g, f.node, to_one) {
                                        continue;
                                    }
                                    match best.get(&f.node) {
                                        Some(&i) => {
                                            let hit = &mut out[i];
                                            hit.3.push(ri as u16);
                                            if f.hops < hit.2 {
                                                hit.2 = f.hops;
                                                hit.4 = f.path;
                                            }
                                        }
                                        None => {
                                            best.insert(f.node, out.len());
                                            out.push((s, f.node, f.hops, vec![ri as u16], f.path));
                                        }
                                    }
                                }
                            }
                        }
                        out
                    },
                    |part| hits.extend(part),
                );
                let distinct = |pick: fn(&Hit) -> NodeId| {
                    hits.iter()
                        .map(pick)
                        .collect::<std::collections::HashSet<_>>()
                        .len()
                };
                let (n_starts, n_ends) = (distinct(|h| h.0), distinct(|h| h.1));
                let note = format!(
                    "{} paths from {n_starts} of {} starts ({}) to {n_ends} targets ({}){}",
                    hits.len(),
                    starts.len(),
                    from.describe(),
                    to.describe(),
                    on(at)
                );
                if count {
                    sink.columns(&[col("paths", Int), col("starts", Int), col("targets", Int)])?;
                    sink.row(vec![
                        Value::Int(hits.len() as i64),
                        Value::Int(n_starts as i64),
                        Value::Int(n_ends as i64),
                    ])?;
                    return Ok(Some(note));
                }
                hits.sort_by(|a, b| {
                    g.key(a.0)
                        .cmp(g.key(b.0))
                        .then_with(|| a.2.cmp(&b.2))
                        .then_with(|| g.key(a.1).cmp(g.key(b.1)))
                });
                let mut cols = vec![
                    col("from", Text),
                    col("from name", Text),
                    col("to", Text),
                    col("to name", Text),
                    col("to type", Text),
                    col("hops", Int),
                    col("rules", Text),
                ];
                if why {
                    cols.push(col("path", Text));
                }
                sink.columns(&cols)?;
                for (s, e, hops, rule_ids, path) in hits.iter().take(limit) {
                    let names: Vec<&str> = rule_ids
                        .iter()
                        .map(|&i| rules[i as usize].name.as_str())
                        .collect();
                    let mut row = vec![
                        Value::text(g.key(*s)),
                        Value::text(g.name(*s)),
                        Value::text(g.key(*e)),
                        Value::text(g.name(*e)),
                        Value::text(g.type_name(*e)),
                        Value::Int(*hops as i64),
                        Value::Text(names.join(", ")),
                    ];
                    if why {
                        row.push(
                            path.as_ref()
                                .map_or(Value::Null, |p| Value::Text(render_path(g, *s, p))),
                        );
                    }
                    sink.row(row)?;
                }
                Ok(Some(note))
            }
            Query::Top {
                targets,
                by_depth,
                node_type,
                at,
                rule,
                limit,
            } => {
                let rules = self.pick(&rule)?;
                let limit = limit.unwrap_or(20);
                let type_id = match &node_type {
                    None => None,
                    Some(t) => Some(g.types.get(t).ok_or_else(|| {
                        format!(
                            "type '{t}' not found; the types are: {}",
                            g.types.names().join(", ")
                        )
                    })?),
                };
                let mut starts = starting_points(g, &rules);
                if !targets {
                    if let Some(t) = type_id {
                        starts.retain(|&n| g.node_type(n) == t);
                    }
                }
                let threads = default_threads();
                if !targets {
                    // For each identity: how many things it reaches, and its longest shortest path.
                    let mut ranked: Vec<(NodeId, i64, i64)> = Vec::with_capacity(starts.len());
                    par_chunks(
                        &starts,
                        threads,
                        |ends, chunk| {
                            chunk
                                .iter()
                                .map(|&s| {
                                    let reached: Vec<NodeId> =
                                        ends.compute(g, &rules, s, at).map(|(e, _)| e).collect();
                                    let longest =
                                        reached.iter().map(|&e| ends.hops(e)).max().unwrap_or(0);
                                    (s, reached.len() as i64, longest as i64)
                                })
                                .collect::<Vec<_>>()
                        },
                        |part| ranked.extend(part),
                    );
                    ranked.sort_by(|a, b| {
                        let (x, y) = if by_depth {
                            ((b.2, b.1), (a.2, a.1))
                        } else {
                            ((b.1, b.2), (a.1, a.2))
                        };
                        x.cmp(&y).then_with(|| g.key(a.0).cmp(g.key(b.0)))
                    });
                    sink.columns(&[
                        col("id", Text),
                        col("name", Text),
                        col("type", Text),
                        col("reach", Int),
                        col("longest path", Int),
                    ])?;
                    for &(n, reach, longest) in ranked.iter().take(limit) {
                        sink.row(vec![
                            Value::text(g.key(n)),
                            Value::text(g.name(n)),
                            Value::text(g.type_name(n)),
                            Value::Int(reach),
                            Value::Int(longest),
                        ])?;
                    }
                    let by = if by_depth { "longest path" } else { "reach" };
                    return Ok(Some(format!(
                        "{} identities ranked by {by}{}",
                        ranked.len(),
                        on(at)
                    )));
                }

                // For each thing reached: how many identities reach it.
                let mut exposure: crate::hash::FxHashMap<NodeId, i64> = Default::default();
                par_chunks(
                    &starts,
                    threads,
                    |ends, chunk| {
                        let mut part: crate::hash::FxHashMap<NodeId, i64> = Default::default();
                        for &s in chunk {
                            for (e, _) in ends.compute(g, &rules, s, at) {
                                *part.entry(e).or_default() += 1;
                            }
                        }
                        part
                    },
                    |part| {
                        for (e, n) in part {
                            *exposure.entry(e).or_default() += n;
                        }
                    },
                );
                let mut ranked: Vec<(NodeId, i64)> = exposure
                    .into_iter()
                    .filter(|&(e, _)| type_id.is_none_or(|t| g.node_type(e) == t))
                    .collect();
                ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| g.key(a.0).cmp(g.key(b.0))));
                let total = starts.len().max(1) as f64;
                sink.columns(&[
                    col("id", Text),
                    col("name", Text),
                    col("type", Text),
                    col("exposure", Int),
                    col("share", Text),
                ])?;
                for &(e, n) in ranked.iter().take(limit) {
                    sink.row(vec![
                        Value::text(g.key(e)),
                        Value::text(g.name(e)),
                        Value::text(g.type_name(e)),
                        Value::Int(n),
                        Value::Text(format!("{:.1}%", n as f64 * 100.0 / total)),
                    ])?;
                }
                Ok(Some(format!(
                    "{} things reachable; exposure counts the {} identities that reach each{}",
                    ranked.len(),
                    starts.len(),
                    on(at)
                )))
            }
            Query::List {
                connections,
                label,
                at,
                limit,
            } => {
                let limit = limit.unwrap_or(usize::MAX);
                let attributes = |list: Vec<(u16, &str)>| -> Value {
                    if list.is_empty() {
                        return Value::Null;
                    }
                    let mut parts: Vec<String> = list
                        .into_iter()
                        .map(|(a, v)| format!("{}={v}", g.attrs.name(a)))
                        .collect();
                    parts.sort();
                    Value::Text(parts.join(", "))
                };
                let (mut shown, mut total) = (0usize, 0usize);
                if !connections {
                    let Some(t) = g.types.get(&label) else {
                        return Err(format!(
                            "type '{label}' not found; the types are: {}",
                            g.types.names().join(", ")
                        ));
                    };
                    sink.columns(&[
                        col("id", Text),
                        col("name", Text),
                        col("type", Text),
                        col("attributes", Text),
                    ])?;
                    for n in 0..g.node_count() as NodeId {
                        if g.node_type(n) != t {
                            continue;
                        }
                        total += 1;
                        if shown < limit {
                            sink.row(vec![
                                Value::text(g.key(n)),
                                Value::text(g.name(n)),
                                Value::text(&label),
                                attributes(g.node_attrs_of(n)),
                            ])?;
                            shown += 1;
                        }
                    }
                } else {
                    let Some(k) = g.kinds.get(&label) else {
                        return Err(format!(
                            "kind '{label}' not found; the kinds are: {}",
                            g.kinds.names().join(", ")
                        ));
                    };
                    sink.columns(&[
                        col("from", Text),
                        col("to", Text),
                        col("kind", Text),
                        col("start", Date),
                        col("end", Date),
                        col("attributes", Text),
                    ])?;
                    for e in 0..g.edge_count() as u32 {
                        if g.edge_kind(e) != k || (at.is_some() && !crate::walk::alive(g, e, at)) {
                            continue;
                        }
                        total += 1;
                        if shown < limit {
                            sink.row(vec![
                                Value::text(g.key(g.edge_from(e))),
                                Value::text(g.key(g.edge_to(e))),
                                Value::text(&label),
                                date_or_null(g.edge_start(e)),
                                date_or_null(g.edge_end(e)),
                                attributes(g.edge_attrs_of(e)),
                            ])?;
                            shown += 1;
                        }
                    }
                }
                let what = if connections { "connections" } else { "things" };
                let more = if shown < total {
                    format!(", showing {shown}")
                } else {
                    String::new()
                };
                Ok(Some(format!("{total} {what} of {label}{}{more}", on(at))))
            }
            Query::Stats => {
                sink.columns(&[col("what", Text), col("label", Text), col("count", Int)])?;
                let mut by_type = std::collections::BTreeMap::<&str, i64>::new();
                for n in 0..g.node_count() as NodeId {
                    *by_type.entry(g.type_name(n)).or_default() += 1;
                }
                let mut by_kind = std::collections::BTreeMap::<&str, i64>::new();
                for e in 0..g.edge_count() as u32 {
                    *by_kind.entry(g.kind_name(e)).or_default() += 1;
                }
                for (what, map) in [("thing", by_type), ("connection", by_kind)] {
                    for (label, n) in map {
                        sink.row(vec![Value::text(what), Value::text(label), Value::Int(n)])?;
                    }
                }
                Ok(Some(format!(
                    "{} things, {} connections, {} changes in the change log",
                    g.node_count(),
                    g.edge_count(),
                    g.pending_changes()
                )))
            }
            Query::Reach {
                from,
                at,
                why,
                rule,
            } => {
                let rules = self.pick(&rule)?;
                let src = g.find(&from)?;
                let mut cols = vec![
                    col("id", Text),
                    col("name", Text),
                    col("type", Text),
                    col("rules", Text),
                ];
                if why {
                    cols.push(col("path", Text));
                }
                sink.columns(&cols)?;
                let mut walker = Walker::new();
                let mut order: Vec<NodeId> = Vec::new();
                let mut found: crate::hash::FxHashMap<NodeId, (Vec<String>, Option<String>)> =
                    Default::default();
                for r in &rules {
                    for f in walker.run(g, r, src, at, why) {
                        let entry = found.entry(f.node).or_insert_with(|| {
                            order.push(f.node);
                            (Vec::new(), f.path.as_ref().map(|p| render_path(g, src, p)))
                        });
                        entry.0.push(r.name.clone());
                    }
                }
                for n in &order {
                    let (names, path) = &found[n];
                    let mut row = vec![
                        Value::text(g.key(*n)),
                        Value::text(g.name(*n)),
                        Value::text(g.type_name(*n)),
                        Value::text(names.join(", ")),
                    ];
                    if why {
                        row.push(path.clone().map_or(Value::Null, Value::Text));
                    }
                    sink.row(row)?;
                }
                Ok(Some(format!(
                    "{} reaches {} things{}",
                    g.name(src),
                    order.len(),
                    on(at)
                )))
            }
            Query::Paths { from, to, at, rule } => {
                let rules = self.pick(&rule)?;
                let (src, dst) = (g.find(&from)?, g.find(&to)?);
                sink.columns(&[
                    col("step", Int),
                    col("from", Text),
                    col("connection", Text),
                    col("to", Text),
                    col("started", Date),
                    col("ended", Date),
                ])?;
                let mut walker = Walker::new();
                for r in &rules {
                    let Some(f) = walker
                        .run(g, r, src, at, true)
                        .into_iter()
                        .find(|f| f.node == dst)
                    else {
                        continue;
                    };
                    let mut here = src;
                    for (i, h) in f.path.unwrap_or_default().iter().enumerate() {
                        let next = h.arrives_at(g);
                        let arrow = match h.dir {
                            crate::rules::Dir::Out => format!("-[{}]->", g.kind_name(h.edge)),
                            crate::rules::Dir::In => format!("<-[{}]-", g.kind_name(h.edge)),
                        };
                        sink.row(vec![
                            Value::Int(i as i64 + 1),
                            Value::text(g.name(here)),
                            Value::Text(arrow),
                            Value::text(g.name(next)),
                            date_or_null(g.edge_start(h.edge)),
                            date_or_null(g.edge_end(h.edge)),
                        ])?;
                        here = next;
                    }
                    return Ok(Some(format!("rule: {}", r.name)));
                }
                Ok(Some(format!(
                    "no path from {} to {}{}",
                    g.name(src),
                    g.name(dst),
                    on(at)
                )))
            }
            Query::Diff {
                since,
                until,
                from,
                to,
                limit,
                rule,
            } => {
                if let Some(u) = until {
                    if since >= u {
                        return Err("'since' must be an earlier day than 'until'".into());
                    }
                }
                let rules = self.pick(&rule)?;
                let (before, after) = (Some(since), until);
                let (d, src) = match (&from, &to) {
                    (Some(f), t) => {
                        let src = g.find(f)?;
                        let mut d = diff_from(g, &rules, src, before, after);
                        if let Some(t) = t {
                            let dst = g.find(t)?;
                            d.gained.retain(|c| c.node == dst);
                            d.lost.retain(|c| c.node == dst);
                            d.gained_total = d.gained.len();
                            d.lost_total = d.lost.len();
                        }
                        (d, Some(src))
                    }
                    (None, Some(t)) => (
                        diff_to(
                            g,
                            &rules,
                            g.find(t)?,
                            before,
                            after,
                            limit.unwrap_or(usize::MAX),
                        ),
                        None,
                    ),
                    (None, None) => return Err("diff needs 'from', 'to', or both".into()),
                };
                sink.columns(&[
                    col("change", Text),
                    col("id", Text),
                    col("name", Text),
                    col("rule", Text),
                    col("path", Text),
                    col("cause", Text),
                ])?;
                for (word, list, started) in [("gained", &d.gained, true), ("lost", &d.lost, false)]
                {
                    for c in list.iter() {
                        sink.row(diff_row(g, &rules, word, c, src, started))?;
                    }
                }
                let span = format!(
                    "between {} and {}",
                    format_date(since),
                    until.map_or("today".into(), format_date)
                );
                let shown = d.gained.len() + d.lost.len();
                let more = if d.gained_total + d.lost_total > shown {
                    format!(" (showing {shown}; raise limit to see more)")
                } else {
                    String::new()
                };
                Ok(Some(format!(
                    "{span}: {} gained, {} lost{more}",
                    d.gained_total, d.lost_total
                )))
            }
            Query::Pairs {
                count,
                at,
                limit,
                rule,
            } => {
                let owned = self.pick(&rule)?;
                let starts = starting_points(g, &owned);
                if count {
                    sink.columns(&[col("starts", Int), col("pairs", Int)])?;
                    let mut pairs = 0usize;
                    par_chunks(
                        &starts,
                        default_threads(),
                        |ends, chunk| {
                            chunk
                                .iter()
                                .map(|&s| ends.compute(g, &owned, s, at).count())
                                .sum::<usize>()
                        },
                        |n| pairs += n,
                    );
                    sink.row(vec![
                        Value::Int(starts.len() as i64),
                        Value::Int(pairs as i64),
                    ])?;
                    return Ok(None);
                }
                sink.columns(&[col("start", Text), col("end", Text), col("rules", Text)])?;
                let names = |ids: &[u16]| {
                    ids.iter()
                        .map(|&i| owned[i as usize].name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let mut sent = 0usize;
                if let Some(limit) = limit {
                    // With a limit, walk in order and stop early.
                    let mut ends = Ends::default();
                    'outer: for &s in &starts {
                        for (end, ids) in ends.compute(g, &owned, s, at) {
                            if sent == limit {
                                break 'outer;
                            }
                            sink.row(vec![
                                Value::text(g.key(s)),
                                Value::text(g.key(end)),
                                Value::Text(names(ids)),
                            ])?;
                            sent += 1;
                        }
                    }
                    return Ok(None);
                }
                let mut failure: Option<String> = None;
                par_chunks(
                    &starts,
                    default_threads(),
                    |ends, chunk| {
                        let mut rows = Vec::new();
                        for &s in chunk {
                            for (end, ids) in ends.compute(g, &owned, s, at) {
                                rows.push((s, end, ids.to_vec()));
                            }
                        }
                        rows
                    },
                    |rows| {
                        for (s, end, ids) in rows {
                            if failure.is_none() {
                                if let Err(e) = sink.row(vec![
                                    Value::text(g.key(s)),
                                    Value::text(g.key(end)),
                                    Value::Text(names(&ids)),
                                ]) {
                                    failure = Some(e);
                                }
                            }
                        }
                    },
                );
                failure.map_or(Ok(None), Err)
            }
        }
    }
}

fn diff_row(
    g: &Graph,
    rules: &[Rule],
    word: &str,
    c: &Change,
    src: Option<NodeId>,
    started: bool,
) -> Vec<Value> {
    let causes: Vec<String> = c
        .causes
        .iter()
        .map(|&e| {
            let (verb, day) = if started {
                ("started", g.edge_start(e))
            } else {
                ("ended", g.edge_end(e))
            };
            format!(
                "{} -[{}]-> {} {verb} {}",
                g.name(g.edge_from(e)),
                g.kind_name(e),
                g.name(g.edge_to(e)),
                format_date(day)
            )
        })
        .collect();
    vec![
        Value::text(word),
        Value::text(g.key(c.node)),
        Value::text(g.name(c.node)),
        Value::text(&rules[c.rule].name),
        Value::Text(render_path(g, src.unwrap_or(c.node), &c.path)),
        Value::Text(causes.join("; ")),
    ]
}

fn date_or_null(day: i32) -> Value {
    if day == crate::time::NEVER_START || day == crate::time::NEVER_END {
        Value::Null
    } else {
        Value::Date(day)
    }
}

fn check_type(g: &Graph, t: &str) -> Result<(), String> {
    if g.types.get(t).is_none() {
        return Err(format!(
            "type '{t}' not found; the types are: {}",
            g.types.names().join(", ")
        ));
    }
    Ok(())
}

/// What `rank_removals` found.
struct Removals<K> {
    /// (removed part, access lost, identities that lose something), most access lost first.
    ranked: Vec<(K, i64, i64)>,
    /// Parts that sit on at least one example path.
    candidates: usize,
    checked: usize,
    complete: bool,
}

impl<K> Removals<K> {
    fn caveat(&self) -> String {
        if self.complete {
            String::new()
        } else {
            format!(
                " (checked the {} busiest; one further down could rank higher)",
                self.checked
            )
        }
    }
}

/// Ranks parts of the graph (things or connections) by the access lost if each were removed:
/// the (identity, end) pairs, with `wanted` ends, that would have no path left.
///
/// 1. One shortest path per pair; `on_path` names the parts of it that may be removed. Each
///    part's count of pairs is an upper bound on what removing it loses, because a pair whose
///    example path avoids the part keeps that path.
/// 2. The busiest parts are walked again from the identities they carry, with the part blocked,
///    until no remaining part's upper bound can enter the top `limit`. `counts(k, end)` says
///    whether an end counts for part `k` (a removed thing does not count as lost access to itself).
#[allow(clippy::too_many_arguments)]
fn rank_removals<K>(
    g: &Graph,
    rules: &[Rule],
    starts: &[NodeId],
    at: Option<i32>,
    wanted: &(dyn Fn(NodeId) -> bool + Sync),
    on_path: impl Fn(&[crate::walk::Hop], NodeId, NodeId, &mut Vec<K>) + Sync,
    block: impl Fn(&mut Ends, Option<K>) + Sync,
    counts: impl Fn(K, NodeId) -> bool + Sync,
    order: impl Fn(&K, &K) -> std::cmp::Ordering,
    limit: usize,
) -> Removals<K>
where
    K: Copy + Eq + std::hash::Hash + Send + Sync,
{
    let limit = limit.max(1);
    let threads = default_threads();
    let mut through: FxHashMap<K, (i64, Vec<NodeId>)> = Default::default();
    par_chunks(
        starts,
        threads,
        |ends, chunk| {
            let mut part: FxHashMap<K, (i64, Vec<NodeId>)> = Default::default();
            let mut parts = Vec::new();
            let w = ends.walker();
            for &s in chunk {
                let mut best: FxHashMap<NodeId, Vec<crate::walk::Hop>> = Default::default();
                for r in rules {
                    for f in w.run(g, r, s, at, true) {
                        if !wanted(f.node) {
                            continue;
                        }
                        let p = f.path.expect("asked for paths");
                        let e = best.entry(f.node).or_insert_with(|| p.clone());
                        if p.len() < e.len() {
                            *e = p;
                        }
                    }
                }
                let mut mine: FxHashSet<K> = Default::default();
                for (&t, p) in &best {
                    parts.clear();
                    on_path(p, s, t, &mut parts);
                    let distinct: FxHashSet<K> = parts.iter().copied().collect();
                    for k in distinct {
                        part.entry(k).or_default().0 += 1;
                        mine.insert(k);
                    }
                }
                for k in mine {
                    part.entry(k).or_default().1.push(s);
                }
            }
            part
        },
        |part| {
            for (k, (n, ss)) in part {
                let e = through.entry(k).or_default();
                e.0 += n;
                e.1.extend(ss);
            }
        },
    );
    let mut candidates: Vec<(K, i64, Vec<NodeId>)> =
        through.into_iter().map(|(k, (n, ss))| (k, n, ss)).collect();
    candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| order(&a.0, &b.0)));

    let budget = (limit * 10).max(200);
    let mut ranked: Vec<(K, i64, i64)> = Vec::new();
    let mut checked = 0;
    let mut complete = true;
    for (k, upper, ss) in &candidates {
        if ranked.len() >= limit && *upper < ranked[limit - 1].1 {
            break;
        }
        if checked == budget {
            complete = false;
            break;
        }
        checked += 1;
        let (mut cut, mut who) = (0i64, 0i64);
        par_chunks(
            ss,
            threads,
            |ends, chunk| {
                let (mut cut, mut who) = (0i64, 0i64);
                for &s in chunk {
                    block(ends, None);
                    let before = ends
                        .compute(g, rules, s, at)
                        .filter(|&(e, _)| wanted(e) && counts(*k, e))
                        .count();
                    block(ends, Some(*k));
                    let after = ends
                        .compute(g, rules, s, at)
                        .filter(|&(e, _)| wanted(e) && counts(*k, e))
                        .count();
                    block(ends, None);
                    if before > after {
                        cut += (before - after) as i64;
                        who += 1;
                    }
                }
                (cut, who)
            },
            |(c, w)| {
                cut += c;
                who += w;
            },
        );
        if cut > 0 {
            ranked.push((*k, cut, who));
            ranked.sort_by(|a, b| (b.1, b.2).cmp(&(a.1, a.2)).then_with(|| order(&a.0, &b.0)));
        }
    }
    ranked.truncate(limit);
    Removals {
        ranked,
        candidates: candidates.len(),
        checked,
        complete,
    }
}

fn on(at: Option<i32>) -> String {
    at.map(|d| format!(" on {}", format_date(d)))
        .unwrap_or_default()
}
