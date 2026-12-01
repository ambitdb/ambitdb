//! The `.ambit` file: the packed graph written to disk exactly as it sits in memory.
//!
//! Opening a file maps it into memory and points each column at its bytes. Nothing is parsed or
//! rebuilt, so opening takes about the same time whatever the size, and only the pages a query
//! reads are loaded from disk.
//!
//! Layout (all numbers little-endian):
//!
//! ```text
//! header    "AMBT", version u32, nodes u64, edges u64, skipped edges u64, base id u64,
//!           section count u32, reserved u32                                  (48 bytes)
//! table     per section: id u32, value size u32, byte offset u64, value count u64  (24 bytes)
//! sections  each starts on a 64-byte boundary
//! ```
//!
//! A file is written to a temporary name and renamed when complete, so a crash never leaves a
//! half-written `.ambit` file behind. Do not change a file while a program has it open.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::mem::size_of;
use std::path::Path;
use std::sync::Arc;

use memmap2::Mmap;

use crate::col::{Col, Pod};
use crate::graph::{Attrs, Csr, Graph, Interner, Strings};
use crate::hash::FxHashMap;

const MAGIC: &[u8; 4] = b"AMBT";
pub const VERSION: u32 = 2;
const HEADER_LEN: usize = 48;
const ENTRY_LEN: usize = 24;
const ALIGN: usize = 64;

// Section ids. Never reuse a number for something else; add new ones at the end.
const NODE_TYPE: u32 = 1;
const TEXT_SPANS: u32 = 2;
const TEXT_BYTES: u32 = 3;
const KEY_ORDER: u32 = 4;
const NODE_ATTR_OWNER: u32 = 5;
const NODE_ATTR_ID: u32 = 6;
const NODE_ATTR_SPANS: u32 = 7;
const NODE_ATTR_BYTES: u32 = 8;
const EDGE_FROM: u32 = 9;
const EDGE_TO: u32 = 10;
const EDGE_KIND: u32 = 11;
const EDGE_START: u32 = 12;
const EDGE_END: u32 = 13;
const EDGE_ATTR_OWNER: u32 = 14;
const EDGE_ATTR_ID: u32 = 15;
const EDGE_ATTR_SPANS: u32 = 16;
const EDGE_ATTR_BYTES: u32 = 17;
const OUT_OFFSETS: u32 = 18;
const OUT_EDGES: u32 = 19;
const IN_OFFSETS: u32 = 20;
const IN_EDGES: u32 = 21;
const LABELS: u32 = 22;

struct Section<'a> {
    id: u32,
    value_size: u32,
    count: u64,
    bytes: &'a [u8],
}

fn section<T: Pod>(id: u32, col: &Col<T>) -> Section<'_> {
    Section {
        id,
        value_size: size_of::<T>() as u32,
        count: col.len() as u64,
        bytes: col.as_bytes(),
    }
}

/// Writes `g` to `path` as a `.ambit` file.
pub fn write(g: &Graph, path: &Path) -> Result<(), String> {
    if !g.delta.is_empty() {
        return write(&g.compacted(), path);
    }
    let labels = encode_labels(&[&g.types, &g.kinds, &g.attrs]);
    let labels = Col::from(labels);
    let sections = [
        section(NODE_TYPE, &g.node_type),
        section(TEXT_SPANS, &g.text.spans),
        section(TEXT_BYTES, &g.text.bytes),
        section(KEY_ORDER, &g.key_order),
        section(NODE_ATTR_OWNER, &g.node_attrs.owner),
        section(NODE_ATTR_ID, &g.node_attrs.attr),
        section(NODE_ATTR_SPANS, &g.node_attrs.values.spans),
        section(NODE_ATTR_BYTES, &g.node_attrs.values.bytes),
        section(EDGE_FROM, &g.edge_from),
        section(EDGE_TO, &g.edge_to),
        section(EDGE_KIND, &g.edge_kind),
        section(EDGE_START, &g.edge_start),
        section(EDGE_END, &g.edge_end),
        section(EDGE_ATTR_OWNER, &g.edge_attrs.owner),
        section(EDGE_ATTR_ID, &g.edge_attrs.attr),
        section(EDGE_ATTR_SPANS, &g.edge_attrs.values.spans),
        section(EDGE_ATTR_BYTES, &g.edge_attrs.values.bytes),
        section(OUT_OFFSETS, &g.out.offsets),
        section(OUT_EDGES, &g.out.edges),
        section(IN_OFFSETS, &g.inc.offsets),
        section(IN_EDGES, &g.inc.edges),
        section(LABELS, &labels),
    ];

    // Work out where each section starts.
    let mut offsets = Vec::with_capacity(sections.len());
    let mut pos = align(HEADER_LEN + ENTRY_LEN * sections.len());
    for s in &sections {
        offsets.push(pos as u64);
        pos = align(pos + s.bytes.len());
    }

    let tmp = path.with_extension("ambit.tmp");
    let err = |e: std::io::Error| format!("cannot write {}: {e}", tmp.display());
    let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp).map_err(err)?);
    let mut head = Vec::with_capacity(HEADER_LEN + ENTRY_LEN * sections.len());
    head.extend_from_slice(MAGIC);
    head.extend_from_slice(&VERSION.to_le_bytes());
    head.extend_from_slice(&(g.node_count() as u64).to_le_bytes());
    head.extend_from_slice(&(g.edge_count() as u64).to_le_bytes());
    head.extend_from_slice(&g.skipped_edges.to_le_bytes());
    head.extend_from_slice(&g.base_id.to_le_bytes());
    head.extend_from_slice(&(sections.len() as u32).to_le_bytes());
    head.extend_from_slice(&0u32.to_le_bytes());
    for (s, off) in sections.iter().zip(&offsets) {
        head.extend_from_slice(&s.id.to_le_bytes());
        head.extend_from_slice(&s.value_size.to_le_bytes());
        head.extend_from_slice(&off.to_le_bytes());
        head.extend_from_slice(&s.count.to_le_bytes());
    }
    w.write_all(&head).map_err(err)?;

    let mut written = head.len();
    let zeros = [0u8; ALIGN];
    for (s, &off) in sections.iter().zip(&offsets) {
        let off = off as usize;
        w.write_all(&zeros[..off - written]).map_err(err)?;
        w.write_all(s.bytes).map_err(err)?;
        written = off + s.bytes.len();
    }
    w.write_all(&zeros[..align(written) - written])
        .map_err(err)?;
    let file = w.into_inner().map_err(|e| err(e.into_error()))?;
    file.sync_all().map_err(err)?;
    drop(file);
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Opens a `.ambit` file without reading it: the graph's columns point into the mapped file.
pub fn open(path: &Path) -> Result<Graph, String> {
    let fail = |msg: String| format!("{}: {msg}", path.display());
    let file = File::open(path).map_err(|e| fail(format!("cannot open: {e}")))?;
    // SAFETY: the file is only read. Changing it while it is open is not supported (see the
    // module comment).
    let map = Arc::new(unsafe { Mmap::map(&file) }.map_err(|e| fail(format!("cannot map: {e}")))?);
    read(&map).map_err(fail)
}

fn read(map: &Arc<Mmap>) -> Result<Graph, String> {
    if map.len() < HEADER_LEN || &map[..4] != MAGIC {
        return Err("not a AmbitDB file".into());
    }
    let u32_at = |p: usize| u32::from_le_bytes(map[p..p + 4].try_into().unwrap());
    let u64_at = |p: usize| u64::from_le_bytes(map[p..p + 8].try_into().unwrap());
    let version = u32_at(4);
    if version != VERSION {
        return Err(format!(
            "file format version {version}, but this AmbitDB reads version {VERSION}; import the data again"
        ));
    }
    let nodes = u64_at(8) as usize;
    let edges = u64_at(16) as usize;
    let skipped = u64_at(24);
    let base_id = u64_at(32);
    let count = u32_at(40) as usize;
    if map.len() < HEADER_LEN + count * ENTRY_LEN {
        return Err("the file is cut short".into());
    }

    let mut table: FxHashMap<u32, (u32, usize, usize)> = FxHashMap::default();
    for i in 0..count {
        let p = HEADER_LEN + i * ENTRY_LEN;
        table.insert(
            u32_at(p),
            (
                u32_at(p + 4),
                u64_at(p + 8) as usize,
                u64_at(p + 16) as usize,
            ),
        );
    }

    // Each column must exist, hold the expected value size, and (when known) the expected count.
    let col = |id: u32, want: Option<usize>| -> Result<(usize, usize, u32), String> {
        let &(size, off, n) = table.get(&id).ok_or(format!("section {id} is missing"))?;
        if let Some(w) = want {
            if n != w {
                return Err(format!("section {id} holds {n} values, expected {w}"));
            }
        }
        Ok((off, n, size))
    };
    fn mapped<T: Pod>(
        map: &Arc<Mmap>,
        (off, n, size): (usize, usize, u32),
        id: u32,
    ) -> Result<Col<T>, String> {
        if size as usize != size_of::<T>() {
            return Err(format!(
                "section {id} has values of {size} bytes, expected {}",
                size_of::<T>()
            ));
        }
        Col::mapped(map, off, n)
    }
    macro_rules! get {
        ($id:expr, $want:expr) => {
            mapped(map, col($id, $want)?, $id)?
        };
    }

    let node_attrs = read_attrs(
        map,
        &col,
        NODE_ATTR_OWNER,
        NODE_ATTR_ID,
        NODE_ATTR_SPANS,
        NODE_ATTR_BYTES,
    )?;
    let edge_attrs = read_attrs(
        map,
        &col,
        EDGE_ATTR_OWNER,
        EDGE_ATTR_ID,
        EDGE_ATTR_SPANS,
        EDGE_ATTR_BYTES,
    )?;
    let labels: Col<u8> = get!(LABELS, None);
    let [types, kinds, attrs] = decode_labels(&labels)?;

    let text = Strings {
        spans: get!(TEXT_SPANS, Some(4 * nodes)),
        bytes: get!(TEXT_BYTES, None),
    };
    if text
        .spans
        .last()
        .is_some_and(|&e| e as usize > text.bytes.len())
    {
        return Err("text section is cut short".into());
    }

    Ok(Graph {
        node_type: get!(NODE_TYPE, Some(nodes)),
        text,
        key_order: get!(KEY_ORDER, Some(nodes)),
        node_attrs,
        edge_from: get!(EDGE_FROM, Some(edges)),
        edge_to: get!(EDGE_TO, Some(edges)),
        edge_kind: get!(EDGE_KIND, Some(edges)),
        edge_start: get!(EDGE_START, Some(edges)),
        edge_end: get!(EDGE_END, Some(edges)),
        edge_attrs,
        out: Csr {
            offsets: get!(OUT_OFFSETS, Some(nodes + 1)),
            edges: get!(OUT_EDGES, Some(edges)),
        },
        inc: Csr {
            offsets: get!(IN_OFFSETS, Some(nodes + 1)),
            edges: get!(IN_EDGES, Some(edges)),
        },
        types,
        kinds,
        attrs,
        skipped_edges: skipped,
        base_id,
        delta: Default::default(),
    })
}

type ColLookup<'a> = dyn Fn(u32, Option<usize>) -> Result<(usize, usize, u32), String> + 'a;

fn read_attrs(
    map: &Arc<Mmap>,
    col: &ColLookup,
    owner: u32,
    id: u32,
    spans: u32,
    bytes: u32,
) -> Result<Attrs, String> {
    let (off, n, size) = col(owner, None)?;
    let check = |s: u32, want: usize| -> Result<(), String> {
        if s as usize != want {
            return Err(format!(
                "attribute section has values of {s} bytes, expected {want}"
            ));
        }
        Ok(())
    };
    check(size, 4)?;
    let owner_col = Col::mapped(map, off, n)?;
    let (o2, n2, s2) = col(id, Some(n))?;
    check(s2, 2)?;
    let (o3, n3, s3) = col(spans, Some(2 * n))?;
    check(s3, 8)?;
    let (o4, n4, s4) = col(bytes, None)?;
    check(s4, 1)?;
    Ok(Attrs {
        owner: owner_col,
        attr: Col::mapped(map, o2, n2)?,
        values: Strings {
            spans: Col::mapped(map, o3, n3)?,
            bytes: Col::mapped(map, o4, n4)?,
        },
    })
}

fn align(n: usize) -> usize {
    n.div_ceil(ALIGN) * ALIGN
}

/// Type, kind and attribute names: for each list, a count, then each name as length + bytes.
fn encode_labels(lists: &[&Interner]) -> Vec<u8> {
    let mut out = Vec::new();
    for list in lists {
        out.extend_from_slice(&(list.len() as u32).to_le_bytes());
        for name in list.names() {
            out.extend_from_slice(&(name.len() as u32).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
        }
    }
    out
}

fn decode_labels(bytes: &[u8]) -> Result<[Interner; 3], String> {
    let mut pos = 0usize;
    let mut take = |n: usize| -> Result<&[u8], String> {
        let s = bytes
            .get(pos..pos + n)
            .ok_or("label section is cut short")?;
        pos += n;
        Ok(s)
    };
    let mut lists: [Interner; 3] = Default::default();
    for list in &mut lists {
        let count = u32::from_le_bytes(take(4)?.try_into().unwrap());
        for _ in 0..count {
            let len = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
            let name = std::str::from_utf8(take(len)?).map_err(|_| "a label is not valid text")?;
            list.intern(name)?;
        }
    }
    Ok(lists)
}
