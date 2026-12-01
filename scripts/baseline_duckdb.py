"""Answers the same question as `ambitdb pairs --rules rules.toml --count` on a generated company,
using DuckDB and plain SQL, to check the count and to time a general-purpose engine.

Usage: uv run --with duckdb python scripts/baseline_duckdb.py DATA_DIR [--threads N]

The SQL mirrors the four rules in src/generate.rs (RULES), with "today" meaning connections
that have not ended. Group nesting uses a recursive query capped at 10 levels, like the rules.
"""

import argparse
import time

import duckdb

QUERY = """
WITH RECURSIVE
  live AS (SELECT "from" AS f, "to" AS t, kind, is_creator FROM edges WHERE "end" IS NULL),
  ancestors(child, anc, depth) AS (
    SELECT id, id, 0 FROM nodes WHERE type = 'group'
    UNION
    SELECT a.child, l.t, a.depth + 1
    FROM ancestors a JOIN live l ON l.f = a.anc AND l.kind = 'child of'
    WHERE a.depth < 10
  ),
  group_perm AS (
    SELECT DISTINCT a.child AS grp, pc.t AS perm
    FROM ancestors a
    JOIN live ga ON ga.f = a.anc AND ga.kind = 'assigned'
    JOIN live rp ON rp.f = ga.t AND rp.kind = 'attached'
    JOIN live pc ON pc.f = rp.t AND pc.kind = 'contains'
  ),
  person_perm AS (
    SELECT DISTINCT m.f AS person, gp.perm
    FROM live m JOIN group_perm gp ON gp.grp = m.t
    WHERE m.kind = 'member of'
  ),
  pairs AS (
    -- key-policy
    SELECT kp.f AS start, pc.t AS perm
    FROM live kp JOIN live pc ON pc.f = kp.t AND pc.kind = 'contains'
    WHERE kp.kind = 'attached' AND kp.f LIKE 'k%'
    UNION
    -- key-role
    SELECT ku.f, pc.t
    FROM live ku
    JOIN live rp ON rp.f = ku.t AND rp.kind = 'attached'
    JOIN live pc ON pc.f = rp.t AND pc.kind = 'contains'
    WHERE ku.kind = 'uses'
    UNION
    -- person-groups
    SELECT person, perm FROM person_perm
    UNION
    -- aws-key-creator
    SELECT ko.f, pp.perm
    FROM live ko
    JOIN nodes k ON k.id = ko.f AND k.vendor = 'aws'
    JOIN person_perm pp ON pp.person = ko.t
    WHERE ko.kind = 'owned by' AND ko.is_creator = 'true'
  )
SELECT count(*) FROM pairs
"""


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("data")
    ap.add_argument("--threads", type=int, default=0, help="0 = DuckDB default (all cores)")
    args = ap.parse_args()

    con = duckdb.connect()
    if args.threads:
        con.execute(f"SET threads = {args.threads}")
    threads = con.execute("SELECT current_setting('threads')").fetchone()[0]

    t0 = time.perf_counter()
    con.execute(f"CREATE TABLE nodes AS SELECT * FROM read_csv('{args.data}/nodes.csv', all_varchar = true)")
    con.execute(f"CREATE TABLE edges AS SELECT * FROM read_csv('{args.data}/edges.csv', all_varchar = true)")
    t1 = time.perf_counter()
    (pairs,) = con.execute(QUERY).fetchone()
    t2 = time.perf_counter()
    print(f"duckdb {duckdb.__version__}, {threads} threads: {pairs} pairs. Load {(t1 - t0) * 1e3:.0f} ms, query {(t2 - t1) * 1e3:.0f} ms.")


if __name__ == "__main__":
    main()
