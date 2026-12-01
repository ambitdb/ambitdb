//! The change log: changes recorded after a `.ambit` file was written, kept in `NAME.ambit.log`
//! next to it.
//!
//! - Changes are only ever appended. Each record carries a checksum, so a record cut short by a
//!   crash is detected; it and anything after it are ignored, with a warning.
//! - A batch of changes is checked against the graph in full before any of it is written, so a
//!   bad change never leaves half a batch in the log.
//! - The log starts with the id of the base it belongs to. After `compact` writes a new base,
//!   an old log no longer matches and is ignored.
//! - Only one program writes at a time: writers hold `NAME.ambit.lock` while they work.
//!
//! There are no daily snapshots: every connection already carries its start and end days, so the
//! base file plus the log hold the whole history. `compact` folds the log into a new base.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::graph::{Graph, NodeId};
use crate::hash::{FxHashMap, FxHashSet};
use crate::time::{parse_date, NEVER_END};

const MAGIC: &[u8; 8] = b"AMBTLOG1";
const HEADER_LEN: usize = 16;

/// One change to the graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// A new thing.
    Add {
        id: String,
        node_type: String,
        name: Option<String>,
        attrs: Vec<(String, String)>,
    },
    /// A new connection, alive from `start` until `end` (`NEVER_END`: still alive).
    Connect {
        from: String,
        to: String,
        kind: String,
        start: i32,
        end: i32,
        attrs: Vec<(String, String)>,
    },
    /// The open connection from `from` to `to` of this kind ends on `day`.
    Disconnect {
        from: String,
        to: String,
        kind: String,
        day: i32,
    },
}

impl Change {
    /// Applies the change to the graph's in-memory overlay.
    pub fn apply(&self, g: &mut Graph) -> Result<(), String> {
        match self {
            Change::Add {
                id,
                node_type,
                name,
                attrs,
            } => g
                .add_node(id, node_type, name.as_deref(), attrs)
                .map(|_| ()),
            Change::Connect {
                from,
                to,
                kind,
                start,
                end,
                attrs,
            } => {
                let (f, t) = (g.find_key(from), g.find_key(to));
                if let (Some(f), Some(t), Some(k)) = (f, t, g.kinds.get(kind)) {
                    if g.open_edge(f, t, k).is_some() && *end == NEVER_END {
                        return Err(format!(
                            "'{from}' already has an open '{kind}' connection to '{to}'"
                        ));
                    }
                }
                g.add_edge(from, to, kind, *start, *end, attrs).map(|_| ())
            }
            Change::Disconnect {
                from,
                to,
                kind,
                day,
            } => g.end_edge(from, to, kind, *day).map(|_| ()),
        }
    }
}

pub fn log_path(db: &Path) -> PathBuf {
    let mut p = db.as_os_str().to_owned();
    p.push(".log");
    PathBuf::from(p)
}

fn lock_path(db: &Path) -> PathBuf {
    let mut p = db.as_os_str().to_owned();
    p.push(".lock");
    PathBuf::from(p)
}

/// Held while writing; removed when dropped.
#[derive(Debug)]
pub struct Lock(PathBuf);

impl Lock {
    pub fn take(db: &Path) -> Result<Lock, String> {
        let path = lock_path(db);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                let _ = writeln!(f, "{}", std::process::id());
                Ok(Lock(path))
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(format!(
                "another ambitdb is changing {}. If none is running, delete {}",
                db.display(),
                path.display()
            )),
            Err(e) => Err(format!("cannot create {}: {e}", path.display())),
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What reading a log found.
pub struct Replay {
    pub changes: Vec<Change>,
    /// A problem that made part or all of the log be ignored.
    pub warning: Option<String>,
}

/// Reads the log for `db` (if any) written for the base with id `base_id`.
pub fn read(db: &Path, base_id: u64) -> Result<Replay, String> {
    let path = log_path(db);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Replay {
                changes: Vec::new(),
                warning: None,
            })
        }
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    if bytes.len() < HEADER_LEN || &bytes[..8] != MAGIC {
        return Err(format!("{} is not a AmbitDB change log", path.display()));
    }
    let log_base = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    if log_base != base_id {
        return Ok(Replay {
            changes: Vec::new(),
            warning: Some(format!(
                "ignoring {}: it belongs to an earlier version of the file (already compacted). You can delete it",
                path.display()
            )),
        });
    }

    let mut changes = Vec::new();
    let mut pos = HEADER_LEN;
    while pos < bytes.len() {
        let rest = &bytes[pos..];
        let record = (rest.len() >= 8)
            .then(|| {
                let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
                let crc = u32::from_le_bytes(rest[4..8].try_into().unwrap());
                let body = rest.get(8..8 + len)?;
                (crc32(body) == crc).then_some((len, body))
            })
            .flatten();
        let Some((len, body)) = record else {
            return Ok(Replay {
                changes,
                warning: Some(format!(
                    "ignoring the last {} bytes of {}: an incomplete write, probably from a crash",
                    bytes.len() - pos,
                    path.display()
                )),
            });
        };
        changes.push(decode(body).map_err(|e| format!("{}: {e}", path.display()))?);
        pos += 8 + len;
    }
    Ok(Replay {
        changes,
        warning: None,
    })
}

/// Checks `changes` against `g`, applies them to it, and appends them to the log.
/// Nothing is written unless every change is valid. The caller must hold the [`Lock`].
pub fn commit(db: &Path, g: &mut Graph, changes: &[Change]) -> Result<(), String> {
    for (i, c) in changes.iter().enumerate() {
        c.apply(g)
            .map_err(|e| format!("change {}: {e}. Nothing was written", i + 1))?;
    }
    if changes.is_empty() {
        return Ok(());
    }

    let path = log_path(db);
    let mut buf = Vec::new();
    let exists = path.exists();
    if !exists {
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&g.base_id.to_le_bytes());
    }
    for c in changes {
        let body = encode(c);
        buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
        buf.extend_from_slice(&crc32(&body).to_le_bytes());
        buf.extend_from_slice(&body);
    }
    let err = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    let mut f: File = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(err)?;
    f.write_all(&buf).map_err(err)?;
    f.sync_all().map_err(err)
}

/// Removes the log after its changes were folded into a new base.
pub fn remove(db: &Path) -> Result<(), String> {
    match std::fs::remove_file(log_path(db)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot remove the change log: {e}")),
    }
}

/// The changes that turn the graph's current state into `current`, a full copy of today's
/// things and connections, as seen on `day`:
/// - things in `current` that are not in the graph are added;
/// - connections in `current` that are not open in the graph start on `day` (rows in `current`
///   with dates that put them outside `day` are left out);
/// - open connections in the graph that are not in `current` end on `day`.
///
/// Things are never removed (their connections end instead), and changes to a thing's type,
/// name or attributes are not tracked yet.
pub fn sync_changes(g: &Graph, current: &Graph, day: i32) -> Result<Vec<Change>, String> {
    let mut changes = Vec::new();
    let attrs_of = |cur: &Graph, list: Vec<(u16, &str)>| -> Vec<(String, String)> {
        list.into_iter()
            .map(|(a, v)| (cur.attrs.name(a).to_string(), v.to_string()))
            .collect()
    };
    for n in 0..current.node_count() as NodeId {
        let key = current.key(n);
        if g.find_key(key).is_none() {
            let name = current.name(n);
            changes.push(Change::Add {
                id: key.to_string(),
                node_type: current.type_name(n).to_string(),
                name: (name != key).then(|| name.to_string()),
                attrs: attrs_of(current, current.node_attrs_of(n)),
            });
        }
    }

    // Today's connections, by (from id, to id, kind).
    let mut wanted: FxHashSet<(&str, &str, &str)> = FxHashSet::default();
    for e in 0..current.edge_count() as u32 {
        // A row that has not started yet or has already ended on `day` is not part of today.
        if !crate::walk::alive(current, e, Some(day)) {
            continue;
        }
        let k = (
            current.key(current.edge_from(e)),
            current.key(current.edge_to(e)),
            current.kind_name(e),
        );
        if wanted.insert(k) {
            let open = match (g.find_key(k.0), g.find_key(k.1), g.kinds.get(k.2)) {
                (Some(f), Some(t), Some(kind)) => g.open_edge(f, t, kind).is_some(),
                _ => false,
            };
            if !open {
                changes.push(Change::Connect {
                    from: k.0.to_string(),
                    to: k.1.to_string(),
                    kind: k.2.to_string(),
                    start: day,
                    end: NEVER_END,
                    attrs: attrs_of(current, current.edge_attrs_of(e)),
                });
            }
        }
    }

    // Open connections that are gone today. Several open copies of one connection end together.
    let mut ended: FxHashMap<(NodeId, NodeId, u16), ()> = FxHashMap::default();
    for e in 0..g.edge_count() as u32 {
        if g.edge_end(e) != NEVER_END {
            continue;
        }
        let (f, t, k) = (g.edge_from(e), g.edge_to(e), g.edge_kind(e));
        if wanted.contains(&(g.key(f), g.key(t), g.kinds.name(k)))
            || ended.insert((f, t, k), ()).is_some()
        {
            continue;
        }
        if g.edge_start(e) >= day {
            return Err(format!(
                "the '{}' connection from '{}' to '{}' started on or after {}; sync days must move forward",
                g.kinds.name(k),
                g.key(f),
                g.key(t),
                crate::time::format_date(day)
            ));
        }
        changes.push(Change::Disconnect {
            from: g.key(f).to_string(),
            to: g.key(t).to_string(),
            kind: g.kinds.name(k).to_string(),
            day,
        });
    }
    Ok(changes)
}

/// Reads a change file (CSV). Columns: `op` (add, connect or disconnect), `id`, `type`, `name`,
/// `from`, `to`, `kind`, `day`. Any other column is an attribute of the added thing or
/// connection. An empty `day` means `default_day`.
pub fn read_change_file(path: &Path, default_day: i32) -> Result<Vec<Change>, String> {
    let mut rdr =
        csv::Reader::from_path(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let headers = rdr
        .headers()
        .map_err(|e| format!("{}: {e}", path.display()))?
        .clone();
    let col = |name: &str| headers.iter().position(|h| h == name);
    let known = ["op", "id", "type", "name", "from", "to", "kind", "day"];
    let op_c = col("op").ok_or_else(|| format!("{} needs an 'op' column", path.display()))?;
    let extra: Vec<(usize, String)> = headers
        .iter()
        .enumerate()
        .filter(|(_, h)| !known.contains(h))
        .map(|(i, h)| (i, h.to_string()))
        .collect();

    let mut changes = Vec::new();
    for (row, rec) in rdr.records().enumerate() {
        let rec = rec.map_err(|e| format!("{}: {e}", path.display()))?;
        let line = row + 2;
        let at = |e: String| format!("{} line {line}: {e}", path.display());
        let field = |name: &str| {
            col(name)
                .and_then(|c| rec.get(c))
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let need = |name: &str| -> Result<String, String> {
            let v = field(name);
            if v.is_empty() {
                Err(at(format!(
                    "'{}' needs a value in the '{name}' column",
                    &rec[op_c]
                )))
            } else {
                Ok(v)
            }
        };
        let day = match field("day").as_str() {
            "" => default_day,
            d => parse_date(d).map_err(at)?,
        };
        let attrs: Vec<(String, String)> = extra
            .iter()
            .filter_map(|(i, name)| {
                rec.get(*i)
                    .filter(|v| !v.is_empty())
                    .map(|v| (name.clone(), v.to_string()))
            })
            .collect();
        changes.push(match rec[op_c].trim() {
            "add" => Change::Add {
                id: need("id")?,
                node_type: need("type")?,
                name: Some(field("name")).filter(|s| !s.is_empty()),
                attrs,
            },
            "connect" => Change::Connect {
                from: need("from")?,
                to: need("to")?,
                kind: need("kind")?,
                start: day,
                end: NEVER_END,
                attrs,
            },
            "disconnect" => Change::Disconnect {
                from: need("from")?,
                to: need("to")?,
                kind: need("kind")?,
                day,
            },
            other => {
                return Err(at(format!(
                    "unknown op '{other}'; use add, connect or disconnect"
                )))
            }
        });
    }
    Ok(changes)
}

// ---- Record encoding: a tag byte, then fields. Text is a u32 length and bytes. ----

fn encode(c: &Change) -> Vec<u8> {
    let mut b = Vec::new();
    fn text(b: &mut Vec<u8>, s: &str) {
        b.extend_from_slice(&(s.len() as u32).to_le_bytes());
        b.extend_from_slice(s.as_bytes());
    }
    fn attrs(b: &mut Vec<u8>, list: &[(String, String)]) {
        b.extend_from_slice(&(list.len() as u32).to_le_bytes());
        for (k, v) in list {
            text(b, k);
            text(b, v);
        }
    }
    match c {
        Change::Add {
            id,
            node_type,
            name,
            attrs: a,
        } => {
            b.push(1);
            text(&mut b, id);
            text(&mut b, node_type);
            b.push(name.is_some() as u8);
            text(&mut b, name.as_deref().unwrap_or(""));
            attrs(&mut b, a);
        }
        Change::Connect {
            from,
            to,
            kind,
            start,
            end,
            attrs: a,
        } => {
            b.push(2);
            text(&mut b, from);
            text(&mut b, to);
            text(&mut b, kind);
            b.extend_from_slice(&start.to_le_bytes());
            b.extend_from_slice(&end.to_le_bytes());
            attrs(&mut b, a);
        }
        Change::Disconnect {
            from,
            to,
            kind,
            day,
        } => {
            b.push(3);
            text(&mut b, from);
            text(&mut b, to);
            text(&mut b, kind);
            b.extend_from_slice(&day.to_le_bytes());
        }
    }
    b
}

fn decode(body: &[u8]) -> Result<Change, String> {
    let mut r = Reader { b: body, pos: 0 };
    let change = match r.byte()? {
        1 => {
            let id = r.text()?;
            let node_type = r.text()?;
            let has_name = r.byte()? == 1;
            let name = r.text()?;
            Change::Add {
                id,
                node_type,
                name: has_name.then_some(name),
                attrs: r.attrs()?,
            }
        }
        2 => Change::Connect {
            from: r.text()?,
            to: r.text()?,
            kind: r.text()?,
            start: r.i32()?,
            end: r.i32()?,
            attrs: r.attrs()?,
        },
        3 => Change::Disconnect {
            from: r.text()?,
            to: r.text()?,
            kind: r.text()?,
            day: r.i32()?,
        },
        t => return Err(format!("unknown change type {t}")),
    };
    if r.pos != body.len() {
        return Err("a change record has extra bytes".into());
    }
    Ok(change)
}

struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        let s = self
            .b
            .get(self.pos..self.pos + n)
            .ok_or("a change record is cut short")?;
        self.pos += n;
        Ok(s)
    }
    fn byte(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn i32(&mut self) -> Result<i32, String> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn text(&mut self) -> Result<String, String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec())
            .map_err(|_| "a change record has invalid text".to_string())
    }
    fn attrs(&mut self) -> Result<Vec<(String, String)>, String> {
        (0..self.u32()?)
            .map(|_| Ok((self.text()?, self.text()?)))
            .collect()
    }
}

/// CRC-32 (the one zip and PNG use), to spot records damaged or cut short.
fn crc32(bytes: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *slot = c;
        }
        t
    });
    let mut c = !0u32;
    for &b in bytes {
        c = table[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_the_standard() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn records_round_trip() {
        let all = [
            Change::Add {
                id: "k1".into(),
                node_type: "key".into(),
                name: Some("Key one".into()),
                attrs: vec![("vendor".into(), "aws".into())],
            },
            Change::Add {
                id: "k2".into(),
                node_type: "key".into(),
                name: None,
                attrs: vec![],
            },
            Change::Connect {
                from: "a".into(),
                to: "b".into(),
                kind: "uses".into(),
                start: 5,
                end: NEVER_END,
                attrs: vec![],
            },
            Change::Disconnect {
                from: "a".into(),
                to: "b".into(),
                kind: "uses".into(),
                day: 9,
            },
        ];
        for c in all {
            assert_eq!(decode(&encode(&c)).unwrap(), c);
        }
    }
}
