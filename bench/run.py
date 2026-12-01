# /// script
# requires-python = ">=3.11"
# dependencies = ["duckdb>=1.4", "psycopg[binary]>=3.2", "neo4j>=5.28", "kuzu==0.11.3"]
# ///
"""AmbitDB against DuckDB, PostgreSQL, Neo4j and Kuzu, on the same data and the same questions.

Usage:  uv run bench/run.py [--sizes 10000,100000] [--engines ambitdb,duckdb,postgres,neo4j,kuzu]

AmbitDB is driven through its CLI (target/release/ambitdb), so this script keeps working while the
internals change. Every answer from every engine is checked against AmbitDB's; a mismatch is
reported, never hidden. PostgreSQL and Neo4j run in Docker, started and removed by this script.

Workloads, on a company made by `ambitdb generate`:
  load    CSV folder -> ready-to-query store. Time and size on disk.
  pairs   Every (start, permission) pair the four rules allow, today. One count.
  reach   Permissions one person or key holds on a past day. Many random starts; p50 and p99.
  diff    Who gained or lost a path to one permission between a past day and today.
"""

from __future__ import annotations

import argparse
import csv
import json
import os
import platform
import random
import re
import shutil
import statistics
import struct
import subprocess
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
AMBITDB = ROOT / "target" / "release" / "ambitdb"
DATA = ROOT / "bench" / "data"
RESULTS = ROOT / "bench" / "results"
SAFE_ID = re.compile(r"^[A-Za-z0-9_]+$")

PAIRS_TIMEOUT = 600.0
QUERY_TIMEOUT = 30.0
# Stop sending one engine reach/diff queries after this many timeouts in a row.
GIVE_UP_AFTER = 3


class Timeout(Exception):
    pass


def sh(*args: str, check: bool = True, **kw) -> subprocess.CompletedProcess:
    return subprocess.run(args, check=check, capture_output=True, text=True, **kw)


def dir_size(p: Path) -> int:
    if p.is_file():
        return p.stat().st_size
    return sum(f.stat().st_size for f in p.rglob("*") if f.is_file())


# ---------------------------------------------------------------------------------------------
# The questions in SQL. A connection is alive on day D if it started on or before D and has not
# ended by D (`end` is the first day it no longer exists). "Today" means it has not ended.
# The four rules are the ones `ambitdb generate` writes into rules.toml.
# ---------------------------------------------------------------------------------------------


def sql_alive(a: str, day: str | None) -> str:
    if day is None:
        return f"{a}.e IS NULL"
    return f"({a}.s <= DATE '{day}' AND ({a}.e IS NULL OR {a}.e > DATE '{day}'))"


def sql_reach(start: str, day: str | None) -> str:
    A = lambda a: sql_alive(a, day)  # noqa: E731
    return f"""
WITH RECURSIVE
  persons(p) AS (
    SELECT id FROM nodes WHERE id = '{start}' AND type = 'person'
    UNION
    SELECT o.t FROM edges o JOIN nodes k ON k.id = o.f
    WHERE o.f = '{start}' AND o.kind = 'owned by' AND o.is_creator = 'true'
      AND k.type = 'key' AND k.vendor = 'aws' AND {A('o')}
  ),
  grp(g, d) AS (
    SELECT m.t, 0 FROM persons JOIN edges m ON m.f = persons.p
    WHERE m.kind = 'member of' AND {A('m')}
    UNION
    SELECT c.t, grp.d + 1 FROM grp JOIN edges c ON c.f = grp.g
    WHERE c.kind = 'child of' AND {A('c')} AND grp.d < 10
  ),
  roles(r) AS (
    SELECT a.t FROM grp JOIN edges a ON a.f = grp.g WHERE a.kind = 'assigned' AND {A('a')}
    UNION
    SELECT u.t FROM edges u JOIN nodes k ON k.id = u.f AND k.type = 'key'
    WHERE u.f = '{start}' AND u.kind = 'uses' AND {A('u')}
  ),
  pols(p) AS (
    SELECT a.t FROM roles JOIN edges a ON a.f = roles.r WHERE a.kind = 'attached' AND {A('a')}
    UNION
    SELECT a.t FROM edges a JOIN nodes k ON k.id = a.f AND k.type = 'key'
    WHERE a.f = '{start}' AND a.kind = 'attached' AND {A('a')}
  )
SELECT count(DISTINCT c.t) FROM pols JOIN edges c ON c.f = pols.p
WHERE c.kind = 'contains' AND {A('c')}
"""


def sql_reached_by(target: str, day: str | None) -> str:
    """Every start that reaches `target` on `day`: the rules walked backward."""
    A = lambda a: sql_alive(a, day)  # noqa: E731
    return f"""
WITH RECURSIVE
  pols(p) AS (SELECT c.f FROM edges c WHERE c.t = '{target}' AND c.kind = 'contains' AND {A('c')}),
  att(x, type) AS (
    SELECT a.f, n.type FROM pols JOIN edges a ON a.t = pols.p JOIN nodes n ON n.id = a.f
    WHERE a.kind = 'attached' AND {A('a')}
  ),
  grp(g, d) AS (
    SELECT a.f, 0 FROM att JOIN edges a ON a.t = att.x
    WHERE att.type = 'role' AND a.kind = 'assigned' AND {A('a')}
    UNION
    SELECT c.f, grp.d + 1 FROM grp JOIN edges c ON c.t = grp.g
    WHERE c.kind = 'child of' AND {A('c')} AND grp.d < 10
  ),
  persons(p) AS (
    SELECT m.f FROM grp JOIN edges m ON m.t = grp.g WHERE m.kind = 'member of' AND {A('m')}
  )
SELECT x FROM att WHERE type = 'key'
UNION
SELECT u.f FROM att JOIN edges u ON u.t = att.x JOIN nodes k ON k.id = u.f AND k.type = 'key'
WHERE att.type = 'role' AND u.kind = 'uses' AND {A('u')}
UNION
SELECT p FROM persons
UNION
SELECT o.f FROM persons JOIN edges o ON o.t = persons.p
JOIN nodes k ON k.id = o.f AND k.type = 'key' AND k.vendor = 'aws'
WHERE o.kind = 'owned by' AND o.is_creator = 'true' AND {A('o')}
"""


def sql_pairs(day: str | None) -> str:
    A = lambda a: sql_alive(a, day)  # noqa: E731
    return f"""
WITH RECURSIVE
  ancestors(child, anc, d) AS (
    SELECT id, id, 0 FROM nodes WHERE type = 'group'
    UNION
    SELECT a.child, c.t, a.d + 1 FROM ancestors a JOIN edges c ON c.f = a.anc
    WHERE c.kind = 'child of' AND {A('c')} AND a.d < 10
  ),
  group_perm AS (
    SELECT DISTINCT a.child AS grp, pc.t AS perm
    FROM ancestors a
    JOIN edges ga ON ga.f = a.anc AND ga.kind = 'assigned' AND {A('ga')}
    JOIN edges rp ON rp.f = ga.t AND rp.kind = 'attached' AND {A('rp')}
    JOIN edges pc ON pc.f = rp.t AND pc.kind = 'contains' AND {A('pc')}
  ),
  person_perm AS (
    SELECT DISTINCT m.f AS person, gp.perm
    FROM edges m JOIN group_perm gp ON gp.grp = m.t
    WHERE m.kind = 'member of' AND {A('m')}
  ),
  pairs AS (
    SELECT kp.f AS start, pc.t AS perm
    FROM edges kp JOIN nodes k ON k.id = kp.f AND k.type = 'key'
    JOIN edges pc ON pc.f = kp.t AND pc.kind = 'contains' AND {A('pc')}
    WHERE kp.kind = 'attached' AND {A('kp')}
    UNION
    SELECT ku.f, pc.t
    FROM edges ku
    JOIN edges rp ON rp.f = ku.t AND rp.kind = 'attached' AND {A('rp')}
    JOIN edges pc ON pc.f = rp.t AND pc.kind = 'contains' AND {A('pc')}
    WHERE ku.kind = 'uses' AND {A('ku')}
    UNION
    SELECT person, perm FROM person_perm
    UNION
    SELECT ko.f, pp.perm
    FROM edges ko
    JOIN nodes k ON k.id = ko.f AND k.vendor = 'aws'
    JOIN person_perm pp ON pp.person = ko.t
    WHERE ko.kind = 'owned by' AND ko.is_creator = 'true' AND {A('ko')}
  )
SELECT count(*) FROM pairs
"""


# ---------------------------------------------------------------------------------------------
# The same questions in Cypher. Things get one label per type and connections one relationship
# type per kind, the way both Neo4j and Kuzu recommend modelling.
# ---------------------------------------------------------------------------------------------

LABEL = {
    "person": "Person",
    "key": "AKey",
    "group": "UGroup",
    "role": "Role",
    "policy": "Policy",
    "permission": "Perm",
    "resource": "Resource",
}
REL = {
    "member of": ("MemberOf", [("person", "group")]),
    "child of": ("ChildOf", [("group", "group")]),
    "assigned": ("Assigned", [("group", "role")]),
    "uses": ("Uses", [("key", "role")]),
    "attached": ("Attached", [("role", "policy"), ("key", "policy")]),
    "contains": ("Contains", [("policy", "permission")]),
    "owned by": ("OwnedBy", [("key", "person")]),
    "on": ("AppliesTo", [("permission", "resource")]),
}


def cy_alive(r: str, day: str | None) -> str:
    if day is None:
        return f"{r}.e IS NULL"
    return f"({r}.s <= date('{day}') AND ({r}.e IS NULL OR {r}.e > date('{day}')))"


def neo_groups(day: str | None, reverse: bool = False) -> str:
    # Quantified path pattern: 0 to 10 alive `child of` hops.
    step = f"(()-[c:ChildOf WHERE {cy_alive('c', day)}]->()){{0,10}}"
    return f"(g0:UGroup) {step} (g:UGroup)"


def neo_reach(day: str | None) -> str:
    A = lambda r: cy_alive(r, day)  # noqa: E731
    return f"""
MATCH (s {{id: $id}})
CALL (s) {{
  MATCH (s:AKey)-[a:Attached]->(pol:Policy) WHERE {A('a')} RETURN pol
  UNION
  MATCH (s:AKey)-[u:Uses]->(:Role)-[a:Attached]->(pol:Policy) WHERE {A('u')} AND {A('a')} RETURN pol
  UNION
  CALL (s) {{
    MATCH (s:Person) RETURN s AS p
    UNION
    MATCH (s:AKey {{vendor: 'aws'}})-[o:OwnedBy]->(p:Person)
    WHERE o.is_creator = 'true' AND {A('o')} RETURN p
  }}
  MATCH (p)-[m:MemberOf]->(g0:UGroup) WHERE {A('m')}
  WITH DISTINCT g0
  MATCH {neo_groups(day)}
  WITH DISTINCT g
  MATCH (g)-[a:Assigned]->(:Role)-[b:Attached]->(pol:Policy) WHERE {A('a')} AND {A('b')}
  RETURN pol
}}
WITH DISTINCT pol
MATCH (pol)-[c:Contains]->(perm:Perm) WHERE {A('c')}
RETURN count(DISTINCT perm) AS n
"""


def neo_reached_by(day: str | None) -> str:
    A = lambda r: cy_alive(r, day)  # noqa: E731
    return f"""
MATCH (y:Perm {{id: $id}})<-[c:Contains]-(pol:Policy) WHERE {A('c')}
WITH DISTINCT pol
CALL (pol) {{
  MATCH (k:AKey)-[a:Attached]->(pol) WHERE {A('a')} RETURN k AS x
  UNION
  MATCH (k:AKey)-[u:Uses]->(:Role)-[a:Attached]->(pol) WHERE {A('u')} AND {A('a')} RETURN k AS x
  UNION
  MATCH (g:UGroup)-[a:Assigned]->(:Role)-[b:Attached]->(pol) WHERE {A('a')} AND {A('b')}
  RETURN g AS x
}}
WITH DISTINCT x
CALL (x) {{
  MATCH (x:AKey) RETURN x AS start
  UNION
  MATCH (x:UGroup)
  MATCH (g0:UGroup) (()-[ch:ChildOf WHERE {cy_alive('ch', day)}]->()){{0,10}} (x)
  WITH DISTINCT g0
  MATCH (p:Person)-[m:MemberOf]->(g0) WHERE {A('m')}
  WITH DISTINCT p
  CALL (p) {{
    RETURN p AS start
    UNION
    MATCH (k:AKey {{vendor: 'aws'}})-[o:OwnedBy]->(p) WHERE o.is_creator = 'true' AND {A('o')}
    RETURN k AS start
  }}
  RETURN start
}}
RETURN DISTINCT start.id AS id
"""


def neo_pairs(day: str | None) -> str:
    A = lambda r: cy_alive(r, day)  # noqa: E731
    return f"""
CALL () {{
  MATCH {neo_groups(day)}
  WITH DISTINCT g0, g
  MATCH (g)-[a:Assigned]->(:Role)-[b:Attached]->(:Policy)-[c:Contains]->(perm:Perm)
  WHERE {A('a')} AND {A('b')} AND {A('c')}
  WITH DISTINCT g0, perm
  MATCH (p:Person)-[m:MemberOf]->(g0) WHERE {A('m')}
  WITH DISTINCT p, perm
  CALL (p, perm) {{
    RETURN p AS start
    UNION
    MATCH (k:AKey {{vendor: 'aws'}})-[o:OwnedBy]->(p) WHERE o.is_creator = 'true' AND {A('o')}
    RETURN k AS start
  }}
  RETURN start, perm
  UNION
  MATCH (start:AKey)-[a:Attached]->(:Policy)-[c:Contains]->(perm:Perm) WHERE {A('a')} AND {A('c')}
  RETURN start, perm
  UNION
  MATCH (start:AKey)-[u:Uses]->(:Role)-[a:Attached]->(:Policy)-[c:Contains]->(perm:Perm)
  WHERE {A('u')} AND {A('a')} AND {A('c')}
  RETURN start, perm
}}
RETURN count(*) AS n
"""


# Kuzu has no UNION inside subqueries, so each rule is collected into its own list.
def kz_groups(day: str | None) -> str:
    return f"-[:ChildOf*0..10 (r, _ | WHERE {cy_alive('r', day)})]->"


def kz_reach(start: str, day: str | None) -> str:
    A = lambda r: cy_alive(r, day)  # noqa: E731
    G = kz_groups(day)
    return f"""
OPTIONAL MATCH (s:AKey {{id: '{start}'}})-[a:Attached]->(:Policy)-[c:Contains]->(perm:Perm)
WHERE {A('a')} AND {A('c')}
WITH collect(DISTINCT perm.id) AS l1
OPTIONAL MATCH (s:AKey {{id: '{start}'}})-[u:Uses]->(:Role)-[a:Attached]->(:Policy)-[c:Contains]->(perm:Perm)
WHERE {A('u')} AND {A('a')} AND {A('c')}
WITH l1, collect(DISTINCT perm.id) AS l2
OPTIONAL MATCH (s:Person {{id: '{start}'}})-[m:MemberOf]->(:UGroup){G}(:UGroup)-[a:Assigned]->(:Role)-[b:Attached]->(:Policy)-[c:Contains]->(perm:Perm)
WHERE {A('m')} AND {A('a')} AND {A('b')} AND {A('c')}
WITH l1, l2, collect(DISTINCT perm.id) AS l3
OPTIONAL MATCH (s:AKey {{id: '{start}'}})-[o:OwnedBy]->(:Person)-[m:MemberOf]->(:UGroup){G}(:UGroup)-[a:Assigned]->(:Role)-[b:Attached]->(:Policy)-[c:Contains]->(perm:Perm)
WHERE s.vendor = 'aws' AND o.is_creator = 'true' AND {A('o')} AND {A('m')} AND {A('a')} AND {A('b')} AND {A('c')}
RETURN l1, l2, l3, collect(DISTINCT perm.id) AS l4
"""


def kz_reached_by(target: str, day: str | None) -> str:
    A = lambda r: cy_alive(r, day)  # noqa: E731
    G = kz_groups(day)
    return f"""
OPTIONAL MATCH (k:AKey)-[a:Attached]->(:Policy)-[c:Contains]->(y:Perm {{id: '{target}'}})
WHERE {A('a')} AND {A('c')}
WITH collect(DISTINCT k.id) AS l1
OPTIONAL MATCH (k:AKey)-[u:Uses]->(:Role)-[a:Attached]->(:Policy)-[c:Contains]->(y:Perm {{id: '{target}'}})
WHERE {A('u')} AND {A('a')} AND {A('c')}
WITH l1, collect(DISTINCT k.id) AS l2
OPTIONAL MATCH (p:Person)-[m:MemberOf]->(:UGroup){G}(:UGroup)-[a:Assigned]->(:Role)-[b:Attached]->(:Policy)-[c:Contains]->(y:Perm {{id: '{target}'}})
WHERE {A('m')} AND {A('a')} AND {A('b')} AND {A('c')}
WITH l1, l2, collect(DISTINCT p.id) AS l3
OPTIONAL MATCH (k:AKey)-[o:OwnedBy]->(p:Person)
WHERE k.vendor = 'aws' AND o.is_creator = 'true' AND {A('o')} AND list_contains(l3, p.id)
RETURN l1, l2, l3, collect(DISTINCT k.id) AS l4
"""


def kz_pairs(day: str | None) -> list[str]:
    """Three counts that add up to all pairs, each computed inside Kuzu (no rows leave it):
    persons; keys through key-policy and key-role; and aws-creator pairs not already in those.
    Persons are reached by one rule only, so their pairs never overlap a key's."""
    A = lambda r: cy_alive(r, day)  # noqa: E731
    G = kz_groups(day)
    E = "CAST([] AS STRING[])"  # collect() over an empty OPTIONAL MATCH gives NULL, not []
    chain = (
        f"-[m:MemberOf]->(:UGroup){G}(:UGroup)-[a:Assigned]->(:Role)-[b:Attached]->(:Policy)-[c:Contains]->(perm:Perm) "
        f"WHERE {A('m')} AND {A('a')} AND {A('b')} AND {A('c')} "
    )
    key_policy = f"(k)-[a2:Attached]->(:Policy)-[c2:Contains]->(q:Perm) WHERE {A('a2')} AND {A('c2')}"
    key_role = f"(k)-[u:Uses]->(:Role)-[a3:Attached]->(:Policy)-[c3:Contains]->(q:Perm) WHERE {A('u')} AND {A('a3')} AND {A('c3')}"
    persons = f"MATCH (p:Person){chain}WITH DISTINCT p, perm RETURN count(*)"
    keys_direct = (
        f"MATCH (k:AKey) OPTIONAL MATCH {key_policy} WITH k, collect(DISTINCT q.id) AS l1 "
        f"OPTIONAL MATCH {key_role} WITH k, l1, collect(DISTINCT q.id) AS l2 "
        f"RETURN sum(size(list_distinct(list_concat(coalesce(l1, {E}), coalesce(l2, {E})))))"
    )
    keys_creator = (
        f"MATCH (p:Person){chain}WITH DISTINCT p, perm "
        f"MATCH (k:AKey)-[o:OwnedBy]->(p) WHERE k.vendor = 'aws' AND o.is_creator = 'true' AND {A('o')} "
        "WITH DISTINCT k, perm "
        f"WHERE NOT EXISTS {{ MATCH {key_policy.replace('(q:Perm)', '(perm)')} }} "
        f"AND NOT EXISTS {{ MATCH {key_role.replace('(q:Perm)', '(perm)')} }} "
        "RETURN count(*)"
    )
    return [persons, keys_direct, keys_creator]


# ---------------------------------------------------------------------------------------------
# Engines. Each one: load(dir) -> (seconds, bytes); pairs(); reach(start, day) -> int;
# reached_by(target, day) -> set; first_query(start, day) -> seconds from cold open; close().
# ---------------------------------------------------------------------------------------------


class AmbitDB:
    name = "AmbitDB CLI"
    note = "CLI, one process per query (includes process start)"

    def __init__(self, work: Path):
        self.work = work

    def version(self) -> str:
        return sh(str(AMBITDB), "--version", check=False).stdout.strip() or "dev"

    def load(self, data: Path):
        self.rules = str(data / "rules.toml")
        self.file = self.work / f"{data.name}.ambit"
        t = time.perf_counter()
        sh(str(AMBITDB), "import", str(data), "--out", str(self.file))
        return time.perf_counter() - t, self.file.stat().st_size

    def _run(self, *args: str, timeout: float) -> str:
        try:
            p = sh(str(AMBITDB), *args, timeout=timeout)
            return p.stdout + p.stderr
        except subprocess.TimeoutExpired as e:
            raise Timeout from e

    def pairs(self) -> int:
        out = self._run("pairs", str(self.file), "--rules", self.rules, "--count", timeout=PAIRS_TIMEOUT)
        return int(re.search(r"(\d+) pairs", out).group(1))

    def reach(self, start: str, day: str | None) -> int:
        args = ["reach", str(self.file), "--rules", self.rules, "--from", start]
        if day:
            args += ["--at", day]
        out = self._run(*args, timeout=QUERY_TIMEOUT)
        m = re.match(r"(\d+) things? reachable", out)
        return int(m.group(1)) if m else 0

    def diff(self, target: str, since: str) -> tuple[int, int]:
        out = self._run(
            "diff", str(self.file), "--rules", self.rules, "--since", since, "--to", target, "--limit", "0",
            timeout=QUERY_TIMEOUT,
        )
        m = re.search(r"(\d+) gained one, (\d+) lost one", out)
        return int(m.group(1)), int(m.group(2))

    def first_query(self, start: str, day: str | None) -> float:
        t = time.perf_counter()
        self.reach(start, day)
        return time.perf_counter() - t

    def close(self):
        pass


class AmbitServer:
    """AmbitDB as a database server (`ambitdb serve --listen`), spoken to over TCP in its own
    binary protocol (docs/PROTOCOL.md), so it is measured exactly like PostgreSQL and Neo4j."""

    name = "AmbitDB server"
    note = "`ambitdb serve --listen`, binary protocol over TCP, connection kept open"

    def __init__(self, work: Path):
        self.work = work
        self.proc = self.sock = None
        self.next_id = 0

    def version(self) -> str:
        return sh(str(AMBITDB), "--version", check=False).stdout.strip() or "dev"

    def load(self, data: Path):
        import socket

        self.rules = str(data / "rules.toml")
        self.file = self.work / f"{data.name}.ambit"
        t = time.perf_counter()
        sh(str(AMBITDB), "import", str(data), "--out", str(self.file))
        self.proc = subprocess.Popen(
            [str(AMBITDB), "serve", str(self.file), "--rules", self.rules, "--listen", "127.0.0.1:0"],
            stderr=subprocess.PIPE, text=True,
        )
        line = self.proc.stderr.readline()
        addr = next(w for w in line.split() if w.startswith("127.0.0.1:")).rstrip(":")
        # Keep reading the server's log so it never blocks on a full pipe.
        threading.Thread(target=lambda: [None for _ in self.proc.stderr], daemon=True).start()
        host, port = addr.split(":")
        self.sock = socket.create_connection((host, int(port)))
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.rf = self.sock.makefile("rb")
        self.sock.sendall(b"AMBT" + struct.pack(">HH", 1, 0))
        self._send(b"H", self._s("ambitdb-bench") + self._s("none") + self._s(""))
        ty, _ = self._read()
        assert ty == b"W", ty
        return time.perf_counter() - t, self.file.stat().st_size

    @staticmethod
    def _s(x: str) -> bytes:
        b = x.encode()
        return struct.pack(">I", len(b)) + b

    def _send(self, ty: bytes, body: bytes):
        self.sock.sendall(ty + struct.pack(">I", len(body)) + body)

    def _read(self):
        head = self.rf.read(5)
        return head[:1], self.rf.read(struct.unpack(">I", head[1:])[0])

    def _ask(self, text: str, params: list[str], timeout: float):
        """Returns (first column of every row, the Done note)."""
        self.next_id += 1
        self.sock.settimeout(timeout)
        body = struct.pack(">I", self.next_id) + self._s(text) + struct.pack(">H", len(params))
        self._send(b"Q", body + b"".join(self._s(p) for p in params))
        firsts, note = [], None
        try:
            while True:
                ty, b = self._read()
                if ty == b"R":
                    n, pos = struct.unpack(">I", b[4:8])[0], 8
                    for _ in range(n):
                        row_first = None
                        for col in range(self.ncols):
                            tag = b[pos]
                            pos += 1
                            if tag == 1:
                                ln = struct.unpack(">I", b[pos:pos + 4])[0]
                                v = b[pos + 4:pos + 4 + ln].decode()
                                pos += 4 + ln
                            elif tag == 2:
                                v = struct.unpack(">q", b[pos:pos + 8])[0]
                                pos += 8
                            elif tag == 3:
                                v = struct.unpack(">i", b[pos:pos + 4])[0]
                                pos += 4
                            else:
                                v = None
                            if col == 0:
                                row_first = v
                            elif col == 1 and text.startswith("pairs"):
                                row_first = v  # pairs count: (starts, pairs)
                        firsts.append(row_first)
                elif ty == b"C":
                    self.ncols = struct.unpack(">H", b[4:6])[0]
                elif ty == b"D":
                    flag = b[12]
                    if flag:
                        ln = struct.unpack(">I", b[13:17])[0]
                        note = b[17:17 + ln].decode()
                    return firsts, note
                elif ty == b"E":
                    raise RuntimeError(b[4:].decode(errors="replace"))
        except (TimeoutError, OSError) as e:
            raise Timeout from e

    def pairs(self) -> int:
        firsts, _ = self._ask("pairs count", [], PAIRS_TIMEOUT)
        return int(firsts[0])

    def reach(self, start: str, day: str | None) -> int:
        text = "reach from $1" + (" at $2" if day else "")
        firsts, _ = self._ask(text, [start] + ([day] if day else []), QUERY_TIMEOUT)
        return len(firsts)

    def diff(self, target: str, since: str) -> tuple[int, int]:
        _, note = self._ask("diff since $1 to $2 limit 0", [since, target], QUERY_TIMEOUT)
        m = re.search(r"(\d+) gained, (\d+) lost", note or "")
        return int(m.group(1)), int(m.group(2))

    def first_query(self, start: str, day: str | None):
        return None  # a server is always open

    def close(self):
        if self.sock:
            try:
                self._send(b"X", b"")
            except OSError:
                pass
            self.sock.close()
        if self.proc:
            self.proc.kill()
            self.proc.wait()


class SetDiff:
    """diff for engines without one: who reaches the target on each day, then compare."""

    def diff(self, target: str, since: str) -> tuple[int, int]:
        before = self.reached_by(target, since)
        after = self.reached_by(target, None)
        return len(after - before), len(before - after)


class DuckDB(SetDiff):
    name = "DuckDB"
    note = "embedded, recursive CTEs, all cores"

    def __init__(self, work: Path):
        import duckdb

        self.duckdb = duckdb
        self.work = work
        self.con = None

    def version(self) -> str:
        return self.duckdb.__version__

    def load(self, data: Path):
        self.file = self.work / f"{data.name}.duckdb"
        self.file.unlink(missing_ok=True)
        t = time.perf_counter()
        self.con = self.duckdb.connect(str(self.file))
        self.con.execute(
            f"CREATE TABLE nodes AS SELECT id, type, vendor FROM read_csv('{data}/nodes.csv', all_varchar = true)"
        )
        self.con.execute(
            f"""CREATE TABLE edges AS SELECT "from" AS f, "to" AS t, kind, start::DATE AS s, "end"::DATE AS e,
                is_creator FROM read_csv('{data}/edges.csv', all_varchar = true)"""
        )
        self.con.execute("CHECKPOINT")
        return time.perf_counter() - t, self.file.stat().st_size

    def _one(self, sql: str, timeout: float):
        timer = threading.Timer(timeout, self.con.interrupt)
        timer.start()
        try:
            return self.con.execute(sql).fetchall()
        except self.duckdb.InterruptException as e:
            raise Timeout from e
        finally:
            timer.cancel()

    def pairs(self) -> int:
        return self._one(sql_pairs(None), PAIRS_TIMEOUT)[0][0]

    def reach(self, start: str, day: str | None) -> int:
        return self._one(sql_reach(start, day), QUERY_TIMEOUT)[0][0]

    def reached_by(self, target: str, day: str | None) -> set:
        return {r[0] for r in self._one(sql_reached_by(target, day), QUERY_TIMEOUT)}

    def first_query(self, start: str, day: str | None) -> float:
        self.con.close()
        t = time.perf_counter()
        self.con = self.duckdb.connect(str(self.file), read_only=True)
        self.reach(start, day)
        return time.perf_counter() - t

    def close(self):
        if self.con:
            self.con.close()


class Postgres(SetDiff):
    name = "PostgreSQL"
    note = "Docker, recursive CTEs, B-tree indexes on (from, kind) and (to, kind)"
    container = "ambitbench-postgres"
    port = 55432

    def __init__(self, work: Path):
        import psycopg

        self.psycopg = psycopg
        self.conn = None

    def version(self) -> str:
        return self.conn.execute("SHOW server_version").fetchone()[0] if self.conn else "17"

    def _start(self):
        sh("docker", "rm", "-f", "-v", self.container, check=False)
        sh(
            "docker", "run", "-d", "--name", self.container, "-e", "POSTGRES_PASSWORD=bench",
            "-p", f"{self.port}:5432", "--shm-size=2g", "postgres:17",
            "-c", "shared_buffers=4GB", "-c", "work_mem=256MB", "-c", "effective_cache_size=16GB",
            "-c", "max_parallel_workers_per_gather=8", "-c", "max_wal_size=8GB",
            "-c", "fsync=off", "-c", "synchronous_commit=off", "-c", "jit=off",
            # Fail a query cleanly before its temporary files fill the disk Docker shares.
            "-c", "temp_file_limit=8GB",
        )
        for _ in range(120):
            try:
                self.conn = self.psycopg.connect(
                    f"host=127.0.0.1 port={self.port} user=postgres password=bench", autocommit=True
                )
                return
            except self.psycopg.OperationalError:
                time.sleep(0.5)
        raise RuntimeError("PostgreSQL did not start")

    def load(self, data: Path):
        self._start()
        c = self.conn
        t = time.perf_counter()
        c.execute("CREATE TABLE nodes (id text PRIMARY KEY, type text, vendor text, exposure text)")
        c.execute("CREATE TABLE edges (f text, t text, kind text, s date, e date, is_creator text)")
        for table in ("nodes", "edges"):
            with open(data / f"{table}.csv", "rb") as src, c.cursor() as cur:
                with cur.copy(f"COPY {table} FROM STDIN (FORMAT csv, HEADER true)") as cp:
                    while chunk := src.read(1 << 20):
                        cp.write(chunk)
        c.execute("CREATE INDEX ON edges (f, kind)")
        c.execute("CREATE INDEX ON edges (t, kind)")
        c.execute("CREATE INDEX ON nodes (type)")
        c.execute("ANALYZE")
        took = time.perf_counter() - t
        size = c.execute("SELECT pg_database_size(current_database())").fetchone()[0]
        return took, size

    def _one(self, sql: str, timeout: float):
        try:
            self.conn.execute(f"SET statement_timeout = {int(timeout * 1000)}")
            return self.conn.execute(sql).fetchall()
        except self.psycopg.errors.QueryCanceled as e:
            raise Timeout from e

    def pairs(self) -> int:
        return self._one(sql_pairs(None), PAIRS_TIMEOUT)[0][0]

    def reach(self, start: str, day: str | None) -> int:
        return self._one(sql_reach(start, day), QUERY_TIMEOUT)[0][0]

    def reached_by(self, target: str, day: str | None) -> set:
        return {r[0] for r in self._one(sql_reached_by(target, day), QUERY_TIMEOUT)}

    def first_query(self, start: str, day: str | None):
        return None  # a server is always open

    def close(self):
        if self.conn:
            self.conn.close()
        sh("docker", "rm", "-f", "-v", self.container, check=False)


class Neo4j(SetDiff):
    name = "Neo4j"
    note = "Docker, Community edition (single-threaded queries), uniqueness constraint on every label's id"
    container = "ambitbench-neo4j"
    port = 57687

    def __init__(self, work: Path):
        import neo4j

        self.neo4j = neo4j
        self.driver = None

    def version(self) -> str:
        if not self.driver:
            return "5"
        return self.driver.execute_query("CALL dbms.components() YIELD versions RETURN versions[0]").records[0][0]

    def _start(self):
        sh("docker", "rm", "-f", "-v", self.container, check=False)
        sh(
            "docker", "run", "-d", "--name", self.container, "-p", f"{self.port}:7687",
            "-v", f"{DATA}:/var/lib/neo4j/import",
            "-e", "NEO4J_AUTH=none",
            "-e", "NEO4J_server_memory_heap_initial__size=4G",
            "-e", "NEO4J_server_memory_heap_max__size=4G",
            "-e", "NEO4J_server_memory_pagecache_size=4G",
            "-e", "NEO4J_db_transaction_timeout=0",
            "neo4j:5-community",
        )
        self.driver = self.neo4j.GraphDatabase.driver(f"bolt://127.0.0.1:{self.port}")
        for _ in range(240):
            try:
                self.driver.verify_connectivity()
                return
            except Exception:
                time.sleep(0.5)
        raise RuntimeError("Neo4j did not start")

    def _run(self, q: str, timeout: float | None = None, **params):
        query = self.neo4j.Query(q, timeout=timeout)
        try:
            with self.driver.session() as s:
                return list(s.run(query, **params))
        except self.neo4j.exceptions.ClientError as e:
            if "timedout" in (e.code or "").lower() or "terminated" in str(e).lower():
                raise Timeout from e
            raise

    def load(self, data: Path):
        self._start()
        t = time.perf_counter()
        for label in LABEL.values():
            self._run(f"CREATE CONSTRAINT IF NOT EXISTS FOR (n:{label}) REQUIRE n.id IS UNIQUE")
        self._run("CALL db.awaitIndexes(600)")
        src = f"file:///{data.name}"
        for typ, label in LABEL.items():
            self._run(
                f"LOAD CSV WITH HEADERS FROM '{src}/nodes.csv' AS row WITH row WHERE row.type = '{typ}' "
                f"CALL (row) {{ CREATE (:{label} {{id: row.id, vendor: row.vendor}}) }} IN TRANSACTIONS OF 50000 ROWS"
            )
        for kind, (rel, ends) in REL.items():
            for a, b in ends:
                self._run(
                    f"LOAD CSV WITH HEADERS FROM '{src}/edges.csv' AS row WITH row WHERE row.kind = '{kind}' "
                    f"CALL (row) {{ MATCH (x:{LABEL[a]} {{id: row.from}}) MATCH (y:{LABEL[b]} {{id: row.to}}) "
                    f"CREATE (x)-[:{rel} {{s: date(row.start), e: date(row.end), is_creator: row.is_creator}}]->(y) }} "
                    "IN TRANSACTIONS OF 50000 ROWS"
                )
        took = time.perf_counter() - t
        # Store files plus transaction log: what the data really takes on disk right after loading.
        du = sh("docker", "exec", self.container, "du", "-sbc", "/data/databases/neo4j", "/data/transactions/neo4j")
        size = int(du.stdout.splitlines()[-1].split()[0])
        return took, size

    def pairs(self) -> int:
        return self._run(neo_pairs(None), PAIRS_TIMEOUT)[0]["n"]

    def reach(self, start: str, day: str | None) -> int:
        return self._run(neo_reach(day), QUERY_TIMEOUT, id=start)[0]["n"]

    def reached_by(self, target: str, day: str | None) -> set:
        return {r["id"] for r in self._run(neo_reached_by(day), QUERY_TIMEOUT, id=target)}

    def first_query(self, start: str, day: str | None):
        return None

    def close(self):
        if self.driver:
            self.driver.close()
        sh("docker", "rm", "-f", "-v", self.container, check=False)


class Kuzu(SetDiff):
    name = "Kuzu"
    note = "embedded graph DB, one node table per type and one rel table per kind"

    def __init__(self, work: Path):
        import kuzu

        self.kuzu = kuzu
        self.work = work
        self.db = self.conn = None

    def version(self) -> str:
        return self.kuzu.__version__

    def _split(self, data: Path) -> Path:
        """Kuzu loads one CSV per table, so the folder is split first (not timed)."""
        out = self.work / f"{data.name}-kuzu-csv"
        if out.exists():
            return out
        out.mkdir(parents=True)
        files, writers = {}, {}

        def w(name, header):
            if name not in writers:
                files[name] = open(out / f"{name}.csv", "w", newline="")
                writers[name] = csv.writer(files[name])
                writers[name].writerow(header)
            return writers[name]

        types = {}
        with open(data / "nodes.csv") as f:
            for row in csv.DictReader(f):
                types[row["id"]] = row["type"]
                w(LABEL[row["type"]], ["id", "vendor"]).writerow([row["id"], row["vendor"]])
        with open(data / "edges.csv") as f:
            for row in csv.DictReader(f):
                rel, _ = REL[row["kind"]]
                a, b = types.get(row["from"]), types.get(row["to"])
                if a is None or b is None:
                    continue
                w(f"{rel}-{a}-{b}", ["from", "to", "s", "e", "is_creator"]).writerow(
                    [row["from"], row["to"], row["start"], row["end"], row["is_creator"]]
                )
        for f in files.values():
            f.close()
        return out

    def load(self, data: Path):
        csvs = self._split(data)
        path = self.work / f"{data.name}.kuzu"
        shutil.rmtree(path, ignore_errors=True)
        path.unlink(missing_ok=True)
        t = time.perf_counter()
        self.path = path
        self.db = self.kuzu.Database(str(path))
        self.conn = self.kuzu.Connection(self.db)
        c = self.conn
        for label in LABEL.values():
            c.execute(f"CREATE NODE TABLE {label}(id STRING PRIMARY KEY, vendor STRING)")
        for rel, ends in REL.values():
            pairs = ", ".join(f"FROM {LABEL[a]} TO {LABEL[b]}" for a, b in ends)
            c.execute(f"CREATE REL TABLE {rel}({pairs}, s DATE, e DATE, is_creator STRING)")
        for label in LABEL.values():
            c.execute(f"COPY {label} FROM '{csvs / label}.csv' (HEADER = true)")
        for rel, ends in REL.values():
            for a, b in ends:
                f = csvs / f"{rel}-{a}-{b}.csv"
                if f.exists():
                    extra = f", from = '{LABEL[a]}', to = '{LABEL[b]}'" if len(ends) > 1 else ""
                    c.execute(f"COPY {rel} FROM '{f}' (HEADER = true{extra})")
        c.execute("CHECKPOINT")
        return time.perf_counter() - t, dir_size(path)

    def _all(self, q: str, timeout: float):
        self.conn.set_query_timeout(int(timeout * 1000))
        try:
            res = self.conn.execute(q)
        except RuntimeError as e:
            if "timeout" in str(e).lower() or "interrupt" in str(e).lower():
                raise Timeout from e
            raise
        rows = []
        while res.has_next():
            rows.append(res.get_next())
        return rows

    def pairs(self) -> int:
        return sum(int(self._all(q, PAIRS_TIMEOUT)[0][0] or 0) for q in kz_pairs(None))

    def reach(self, start: str, day: str | None) -> int:
        return len(set().union(*(lst or [] for lst in self._all(kz_reach(start, day), QUERY_TIMEOUT)[0])))

    def reached_by(self, target: str, day: str | None) -> set:
        return set().union(*(lst or [] for lst in self._all(kz_reached_by(target, day), QUERY_TIMEOUT)[0]))

    def first_query(self, start: str, day: str | None) -> float:
        self.conn = self.db = None
        t = time.perf_counter()
        self.db = self.kuzu.Database(str(self.path), read_only=True)
        self.conn = self.kuzu.Connection(self.db)
        self.reach(start, day)
        return time.perf_counter() - t

    def close(self):
        self.conn = self.db = None


ENGINES = {"ambitdb": AmbitDB, "ambitdb-server": AmbitServer, "duckdb": DuckDB, "postgres": Postgres, "neo4j": Neo4j, "kuzu": Kuzu}


# ---------------------------------------------------------------------------------------------
# Running.
# ---------------------------------------------------------------------------------------------


def pct(xs: list[float], p: float) -> float:
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(round(p / 100 * (len(xs) - 1))))]


def timed_series(fn, items, label):
    """Runs fn on every item. Returns (answers, seconds) or marks the engine as timed out."""
    answers, times, misses = {}, [], 0
    for it in items:
        t = time.perf_counter()
        try:
            answers[it] = fn(it)
            times.append(time.perf_counter() - t)
            misses = 0
        except Timeout:
            answers[it] = "timeout"
            misses += 1
            if misses >= GIVE_UP_AFTER:
                print(f"    {label}: {GIVE_UP_AFTER} timeouts in a row, giving up")
                return answers, None
    return answers, times


def bench_size(people: int, engines: list[str], args) -> dict:
    data = DATA / f"company-{people}"
    if not (data / "edges.csv").exists():
        sh(str(AMBITDB), "generate", str(data), "--people", str(people), "--seed", str(args.seed))
    stats = sh(str(AMBITDB), "stats", str(data)).stdout.splitlines()[0]
    nodes, edges = map(int, re.findall(r"(\d+)", stats)[:2])
    work = DATA / "work"
    work.mkdir(parents=True, exist_ok=True)

    rng = random.Random(args.seed)
    with open(data / "nodes.csv") as f:
        ids = [(r["id"], r["type"]) for r in csv.DictReader(f)]
    starts = [i for i, t in ids if t in ("person", "key")]
    perms = [i for i, t in ids if t == "permission"]
    reach_starts = rng.sample(starts, min(args.reach, len(starts)))
    diff_targets = rng.sample(perms, min(args.diff, len(perms)))
    assert all(SAFE_ID.match(x) for x in reach_starts + diff_targets)

    print(f"\n== {people:,} people: {nodes:,} things, {edges:,} connections ==")
    out = {"people": people, "nodes": nodes, "edges": edges, "engines": {}}
    truth: dict[str, dict] = {}
    for key in engines:
        eng = ENGINES[key](work)
        r: dict = {"note": eng.note}
        out["engines"][key] = r
        print(f"  {eng.name}")
        try:
            r["load_s"], r["size_bytes"] = eng.load(data)
            r["version"] = eng.version()
            print(f"    load {r['load_s']:.2f} s, {r['size_bytes'] / 1e6:.1f} MB")

            # A failure here is a result for this workload only; reach and diff still run.
            t = time.perf_counter()
            try:
                r["pairs"] = eng.pairs()
                r["pairs_s"] = time.perf_counter() - t
                print(f"    pairs {r['pairs']:,} in {r['pairs_s']:.2f} s")
            except Timeout:
                r["pairs"] = "timeout"
                print(f"    pairs: timed out after {PAIRS_TIMEOUT:.0f} s")
            except Exception as e:  # out of memory or disk, typically
                r["pairs"] = "failed"
                r["pairs_error"] = f"{type(e).__name__}: {e}"[:300]
                r["pairs_s_until_failure"] = time.perf_counter() - t
                print(f"    pairs: failed after {r['pairs_s_until_failure']:.0f} s: {r['pairs_error'][:120]}")

            # A few untimed queries first, so caches are warm for every engine alike.
            for s in reach_starts[:5]:
                try:
                    eng.reach(s, args.at)
                except Timeout:
                    pass
            answers, times = timed_series(lambda s: eng.reach(s, args.at), reach_starts, "reach")
            r["reach"] = answers
            if times:
                r["reach_p50_ms"], r["reach_p99_ms"] = pct(times, 50) * 1e3, pct(times, 99) * 1e3
                print(f"    reach p50 {r['reach_p50_ms']:.1f} ms, p99 {r['reach_p99_ms']:.1f} ms")

            answers, times = timed_series(lambda y: eng.diff(y, args.since), diff_targets, "diff")
            r["diff"] = answers
            if times:
                r["diff_p50_ms"], r["diff_p99_ms"] = pct(times, 50) * 1e3, pct(times, 99) * 1e3
                print(f"    diff p50 {r['diff_p50_ms']:.1f} ms, p99 {r['diff_p99_ms']:.1f} ms")

            first = eng.first_query(reach_starts[0], args.at)
            if first is not None:
                r["first_query_ms"] = first * 1e3
                print(f"    open + first query {r['first_query_ms']:.1f} ms")
        except Exception as e:  # one engine failing must not hide the others' results
            r["error"] = f"{type(e).__name__}: {e}"
            print(f"    error: {r['error']}")
        finally:
            eng.close()
        if key == "ambitdb":
            truth = r

    # Every answer is checked against AmbitDB's.
    for key, r in out["engines"].items():
        if key == "ambitdb" or not truth:
            continue
        wrong = []
        if r.get("pairs") not in (None, "timeout", "failed") and r["pairs"] != truth.get("pairs"):
            wrong.append(f"pairs {r['pairs']} vs {truth.get('pairs')}")
        for field in ("reach", "diff"):
            for q, v in r.get(field, {}).items():
                if v != "timeout" and v != truth.get(field, {}).get(q):
                    wrong.append(f"{field} {q}: {v} vs {truth.get(field, {}).get(q)}")
        r["mismatches"] = wrong
        if wrong:
            print(f"  !! {ENGINES[key].name} disagrees with AmbitDB on {len(wrong)} answers, e.g. {wrong[:3]}")
    return out


def fmt_ms(v) -> str:
    if v is None:
        return "—"
    if v >= 1000:
        return f"{v / 1e3:.2f} s"
    return f"{v:.0f} ms" if v >= 10 else (f"{v:.1f} ms" if v >= 1 else f"{v:.2f} ms")


def markdown(results: dict) -> str:
    lines = [
        f"Machine: {results['machine']}. AmbitDB CLI starts one process per query, so its "
        "times include process start; the other engines answer over an open connection.",
        f"Reach is on {results['at']}; diff compares {results['since']} with today. "
        f"{results['reach_n']} reach queries and {results['diff_n']} diff queries per size, the same for every engine.",
        "",
    ]
    for size in results["sizes"]:
        lines += [
            f"### {size['people']:,} people ({size['nodes']:,} things, {size['edges']:,} connections)",
            "",
            "| Engine | Load | Size | All pairs | Reach p50 | Reach p99 | Diff p50 | Diff p99 | Open + first query | Same answers |",
            "|---|---|---|---|---|---|---|---|---|---|",
        ]
        for key, r in size["engines"].items():
            if "error" in r:
                lines.append(f"| {ENGINES[key].name} | error: {r['error'][:60]} |" + " |" * 8)
                continue
            pairs = {"timeout": "timeout", "failed": "failed"}.get(r.get("pairs"), None) or fmt_ms(r.get("pairs_s", 0) * 1e3)
            same = "reference" if key == "ambitdb" else ("yes" if not r.get("mismatches") else f"**no ({len(r['mismatches'])})**")
            lines.append(
                f"| {ENGINES[key].name} {r.get('version', '')} | {r['load_s']:.1f} s | {r['size_bytes'] / 1e6:.0f} MB | {pairs} "
                f"| {fmt_ms(r.get('reach_p50_ms'))} | {fmt_ms(r.get('reach_p99_ms'))} "
                f"| {fmt_ms(r.get('diff_p50_ms'))} | {fmt_ms(r.get('diff_p99_ms'))} "
                f"| {fmt_ms(r.get('first_query_ms'))} | {same} |"
            )
        lines.append("")
    lines.append("Setup per engine:")
    for key in results["engine_keys"]:
        lines.append(f"- **{ENGINES[key].name}**: {ENGINES[key].note}")
    return "\n".join(lines)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--sizes", default="10000,100000", help="people per company, comma separated")
    ap.add_argument("--engines", default=",".join(ENGINES))
    ap.add_argument("--reach", type=int, default=200, help="reach queries per size")
    ap.add_argument("--diff", type=int, default=50, help="diff queries per size")
    ap.add_argument("--at", default="2026-06-01", help="past day for reach")
    ap.add_argument("--since", default="2026-06-01", help="first day for diff")
    ap.add_argument("--seed", type=int, default=1)
    args = ap.parse_args()

    engines = args.engines.split(",")
    if engines[0] != "ambitdb":
        engines = ["ambitdb"] + [e for e in engines if e != "ambitdb"]
    sh("cargo", "build", "--release", "--quiet", cwd=ROOT)
    DATA.mkdir(parents=True, exist_ok=True)

    machine = f"{platform.machine()} {platform.system()} {platform.release()}, {os.cpu_count()} cores"
    if platform.system() == "Darwin":
        chip = sh("sysctl", "-n", "machdep.cpu.brand_string", check=False).stdout.strip()
        mem = int(sh("sysctl", "-n", "hw.memsize", check=False).stdout.strip() or 0) // 2**30
        machine = f"{chip}, {os.cpu_count()} cores, {mem} GB, macOS {platform.mac_ver()[0]}"
    commit = sh("git", "rev-parse", "--short", "HEAD", check=False, cwd=ROOT).stdout.strip() or "uncommitted"

    results = {
        "date": time.strftime("%Y-%m-%d"),
        "commit": commit,
        "machine": machine,
        "at": args.at,
        "since": args.since,
        "reach_n": args.reach,
        "diff_n": args.diff,
        "engine_keys": engines,
        "sizes": [bench_size(int(n), engines, args) for n in args.sizes.split(",")],
    }
    RESULTS.mkdir(parents=True, exist_ok=True)
    stem = RESULTS / f"{results['date']}-{commit}"
    stem.with_suffix(".json").write_text(json.dumps(results, indent=1, default=str))
    md = markdown(results)
    stem.with_suffix(".md").write_text(md + "\n")
    print("\n" + md)
    print(f"\nWrote {stem}.json and {stem}.md")


if __name__ == "__main__":
    main()
