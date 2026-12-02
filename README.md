<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/brand/ambit-logo-dark.svg">
  <img alt="AmbitDB, the access graph database" src="assets/brand/ambit-logo.svg" height="120">
</picture>

**Who can reach what: today, or on any day in the past.**

[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-7C3AED?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-stable-7C3AED?style=flat-square&logo=rust)](https://www.rust-lang.org)
[![Status: prototype](https://img.shields.io/badge/status-prototype-8C959F?style=flat-square)](#status)

[Quickstart](#quickstart) · [Guide](docs/GUIDE.md) · [Protocol](docs/PROTOCOL.md) · [Benchmarks](#benchmarks) · [How it works](#how-it-works)

</div>

> [!WARNING]
> AmbitDB is an early prototype. The file format, the query language and the wire protocol can
> still change before 1.0. Keep your source CSVs.

AmbitDB is a small, fast database for one kind of question: **who can reach what**. You give it
things (keys, people, roles, groups, servers, databases) and the connections between them, each
with the dates it was true. AmbitDB follows the chains, and tells you:

- **what** a key or person can reach, today or on any past day,
- **how**: the exact path, hop by hop, with the dates of each connection,
- **what changed** between two days, and **which connection caused it**,
- **where the risk is**: who reaches the most, what is most exposed, and which grant or unused
  access to remove first.

It runs as a single binary: a CLI and shell for people, and a server with its own binary protocol
for programs.

## See it

A tiny company. Dotted arrows have ended; every arrow knows when it started.

```mermaid
flowchart LR
  key["CI deploy key"] -->|"uses · since Nov 3"| deploy["Deploy role"]
  deploy -->|"deploys to"| build["Build server"]
  deploy -->|"reads secrets · since Nov 17"| vault["Secrets vault"]
  vault -->|"holds password"| db[("Customer database")]
  dev["Developer"] -->|"member of"| eng["Engineering group"]
  con["Contractor"] -->|"member of · since Nov 24"| eng
  eng -.->|"temporary admin · Nov 10 → 24"| admin["Admin role"]
  admin -->|"reads and writes"| db
  admin -->|"manages"| bucket["Backup bucket"]
  eng -->|"pushes code"| repo["Source code"]
```

What can the CI key reach, now and on November 10?

```console
$ ambitdb shell tests/fixtures/company
ambitdb> reach from "CI deploy key"
id      name               type      rules
──────  ─────────────────  ────────  ─────
deploy  Deploy role        role      any
build   Build server       server    any
vault   Secrets vault      vault     any
db      Customer database  database  any
(4 rows, 0.1 ms) CI deploy key reaches 4 things

ambitdb> reach from "CI deploy key" at 2026-11-10
id      name          type    rules
──────  ────────────  ──────  ─────
deploy  Deploy role   role    any
build   Build server  server  any
(2 rows, 0.0 ms) CI deploy key reaches 2 things on 2026-11-10
```

How does it get to the customer database?

```console
ambitdb> paths from key to db
step  from           connection           to                 started     ended
────  ─────────────  ───────────────────  ─────────────────  ──────────  ─────
1     CI deploy key  -[uses]->            Deploy role        2026-11-03
2     Deploy role    -[reads secrets]->   Secrets vault      2026-11-17
3     Secrets vault  -[holds password]->  Customer database  2026-11-03
(3 rows, 0.0 ms) rule: any
```

Who gained or lost a way into the customer database since November 10, and why?

```console
$ ambitdb diff tests/fixtures/company --since 2026-11-10 --to "Customer database"
Paths to Customer database, between 2026-11-10 and today: 2 gained one, 2 lost one.
  + Deploy role
      Deploy role -[reads secrets]-> Secrets vault -[holds password]-> Customer database
      cause: Deploy role -[reads secrets]-> Secrets vault, started 2026-11-17
  + CI deploy key
      CI deploy key -[uses]-> Deploy role -[reads secrets]-> Secrets vault -[holds password]-> Customer database
      cause: Deploy role -[reads secrets]-> Secrets vault, started 2026-11-17
  - Developer
      Developer -[member of]-> Engineering group -[temporary admin]-> Admin role -[reads and writes]-> Customer database
      cause: Engineering group -[temporary admin]-> Admin role, ended 2026-11-24
  - Engineering group
      Engineering group -[temporary admin]-> Admin role -[reads and writes]-> Customer database
      cause: Engineering group -[temporary admin]-> Admin role, ended 2026-11-24
```

Who has the most access, and who can reach the customer database?

```console
ambitdb> top identities limit 3
id      name           type    reach  longest path
──────  ─────────────  ──────  ─────  ────────────
key     CI deploy key  key     4      3
deploy  Deploy role    role    3      2
con     Contractor     person  2      2
(3 rows, 0.5 ms) 11 identities ranked by reach

ambitdb> exposure of "Customer database"
group  identities  of all  share
─────  ──────────  ──────  ──────
role   2           2       100.0%
key    1           1       100.0%
vault  1           1       100.0%
(3 rows, 0.1 ms) 4 of 11 identities (36.4%) can reach Customer database, grouped by type
```

What should be removed first? `chokepoints` ranks the things that access passes through, and
`unused` ranks grants nobody has used lately, both by the access that would really be lost:

```console
ambitdb> chokepoints to "Customer database"
id      name           type   access lost  identities
──────  ─────────────  ─────  ───────────  ──────────
vault   Secrets vault  vault  2            2
deploy  Deploy role    role   1            1
(2 rows, 0.3 ms) 2 things sit in the middle of access to "Customer database"; ranked by the access lost if each one is removed

ambitdb> unused days 20 at 2026-12-01
from   from name          kind              to      to name            last used   idle days  access lost  identities
─────  ─────────────────  ────────────────  ──────  ─────────────────  ──────────  ─────────  ───────────  ──────────
eng    Engineering group  pushes code       repo    Source code        2026-09-01  91         3            3
admin  Admin role         manages           bucket  Backup bucket      2026-11-05  26         1            1
admin  Admin role         reads and writes  db      Customer database  never                  1            1
(3 rows, 0.3 ms) 3 connections unused for 20 days before 2026-12-01; 3 of them give access to anything; ranked by the access lost if each one is removed
```

Every output above is real; the data is in [`tests/fixtures/company`](tests/fixtures/company).

## Why AmbitDB

- **Time travel is built in.** Every connection carries the day it started and the day it ended,
  so one file holds the whole history. Ask about any day without snapshots, and record each day's
  state with one command (`ambitdb sync`).
- **Answers come with reasons.** `paths` shows the chain hop by hop; `diff` names the connection
  whose start or end changed the answer.
- **Questions security teams ask, in one line.** Rank identities by blast radius or path depth,
  targets by exposure, chokepoints and unused grants by the access they really carry, and find
  every path between two groups (`find from type key where vendor=aws to type database`).
- **Rules say which chains count.** "A person, through any number of nested groups, to a role, to
  what the role holds" is a few lines of TOML, not a recursive query
  ([rules](docs/GUIDE.md#rules)).
- **Fast where it matters.** On a graph of 1 million people and 10.9 million connections, a
  lookup over the network takes 0.1 ms (9x faster than PostgreSQL), and all 319 million access
  pairs are computed in 4.2 s, where PostgreSQL, Neo4j and Kuzu could not finish
  ([benchmarks](#benchmarks)).
- **Small.** One Rust binary and one data file. A `.ambit` file is memory-mapped, not loaded, so it
  opens in milliseconds at any size.

## Quickstart

**1. Install** (needs [Rust](https://rustup.rs)):

```sh
cargo install --git https://github.com/ambitdb/ambitdb
```

**2. Load your data.** Two CSV files: things (`id,type,name`) and connections
(`from,to,kind,start,end`). See [data files](docs/GUIDE.md#data-files).

```sh
ambitdb import my-data/ --out company.ambit
```

**3. Ask.**

```sh
ambitdb shell company.ambit
ambitdb> reach from alice at 2026-06-01 why
```

**4. Serve it to your programs.**

```console
$ ambitdb serve company.ambit --rules rules.toml --listen
AmbitDB 0.1.0 listening on 127.0.0.1:7744: 475000 things, 1093522 connections
```

Programs connect on port 7744 and speak AmbitDB's binary protocol, documented byte by byte in
[docs/PROTOCOL.md](docs/PROTOCOL.md): typed result tables, row batches, `$1` parameters, and
versioned handshakes. To serve other machines, several databases, users with tokens and TLS, see
[docs/SERVER.md](docs/SERVER.md).

**Drivers:**

- **Python**: [ambitdb-python](https://github.com/ambitdb/ambitdb-python), pure Python, with
  pandas DataFrames.

  ```python
  import ambitdb

  with ambitdb.connect("ambitdb://localhost:7744/acme") as db:
      for row in db.query("reach from $1 at $2", "CI deploy key", "2026-11-10"):
          print(row["id"], row["name"])
  ```

- **JDBC**: [ambitdb-jdbc](https://github.com/ambitdb/ambitdb-jdbc), for DataGrip, DBeaver,
  IntelliJ, BI tools and Java programs.

Want something to play with? `ambitdb generate demo/ --people 100000` writes a realistic company
of any size, with its rules.

## Benchmarks

The same questions, on the same generated company of **1 million people and 10.9 million
connections**, against four databases people already use for this. Every engine's answers are
checked against AmbitDB's, and every answer matched.

**One lookup:** *what can this key or person reach on June 1?*

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/bench/reach-dark.svg">
  <img alt="Reach, median time per query" src="assets/bench/reach.svg" width="760">
</picture>

**Time travel:** *who gained or lost access to this permission since June 1?*

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/bench/diff-dark.svg">
  <img alt="Diff, median time per query" src="assets/bench/diff.svg" width="760">
</picture>

**Everything at once:** *every (key or person, permission) pair, today.*

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/bench/pairs-dark.svg">
  <img alt="All pairs, total time" src="assets/bench/pairs.svg" width="760">
</picture>

At 1,000,000 people (4.75M things, 10.9M connections):

| | Reach (median) | Diff (median) | All pairs | Load from CSV | Size on disk |
|---|---|---|---|---|---|
| **AmbitDB** server | **0.10 ms** | **0.14 ms** | **4.2 s** | 6.8 s | 644 MB |
| PostgreSQL 17 | 0.86 ms | 2.0 ms | failed: temporary files over 8 GB | 30 s | 1.6 GB |
| DuckDB 2.0 | 33 ms | 156 ms | 21 s | **0.9 s** | **159 MB** |
| Neo4j 5.26 | 700 ms | 3.0 ms | failed: out of memory | 244 s | 6.4 GB |
| Kuzu 0.11 | 6.8 s | 7.1 s | failed: out of memory | 3.8 s | 580 MB |

All pairs means 319 million (key or person, permission) pairs. On this machine PostgreSQL, Neo4j
and Kuzu stopped with the errors above; with more memory or disk they may finish, in minutes rather
than seconds (at 100,000 people they took 125 s, 82 s and 29 s, against AmbitDB's 0.3 s).

Where AmbitDB does not win: **DuckDB loads 7x faster and stores the same data in a quarter of the
space**, because it compresses its columns, while AmbitDB stores the graph uncompressed so it can
be memory-mapped as is. Run as a one-off CLI command instead of a server, AmbitDB pays a few
milliseconds to start a process per query (9.5 ms per reach at this size), so use the server, or
the shell, for many small questions.

Full results, with p99 and the CLI: [1 million people](bench/results/2026-12-01-1m.md),
[10,000 and 100,000 people](bench/results/2026-12-01.md).

<details>
<summary><b>How this was measured</b></summary>

- **Data:** `ambitdb generate --people 1000000` (seed 1; also 10,000 and 100,000): people in
  nested groups (10 levels, a few loops), keys, roles, policies, permissions, resources; about 10%
  of connections already ended. The four rules are the ones `generate` writes.
- **Questions:** 200 random people and keys for reach (on 2026-06-01), 50 random permissions for
  diff (2026-06-01 against today), the same for every engine. Five warm-up queries per engine are
  not timed.
- **Same answers:** every count from every engine is compared with AmbitDB's; all matched.
- **AmbitDB** runs as `ambitdb serve --listen` and is asked over TCP in its binary protocol, with
  one connection kept open. Diff asks for counts only (`limit 0`), the same work the others do.
- **PostgreSQL 17** and **Neo4j 5.26 Community** run in Docker (4 GB shared buffers / 4 GB heap
  and page cache), with indexes on every lookup column. Their times include the network
  trip into Docker's virtual machine, which native installs would not pay. Neo4j Community runs
  each query on one thread; its parallel runtime is in the Enterprise edition only. PostgreSQL's
  temporary files are capped at 8 GB (`temp_file_limit`) so a runaway query cannot fill the disk.
- **All pairs** is stopped after 10 minutes. An engine whose all-pairs query fails is still
  measured on reach and diff.
- **DuckDB 2.0** and **Kuzu 0.11** run embedded in the benchmark's Python process, on all cores.
- **Queries:** SQL engines get recursive CTEs written for these four rules; graph engines get
  idiomatic Cypher, with one node label per type and one relationship type per kind. All queries
  are in [`bench/run.py`](bench/run.py); improvements that make another engine faster are welcome.
- **Machine:** Apple M3 Pro, 11 cores, 36 GB, macOS 26.5, 2026-12-01. At 1 million people,
  PostgreSQL, Neo4j and Kuzu come from a second run on the same data, after the harness was changed
  to keep measuring reach and diff when all pairs fails; AmbitDB's answers were identical in both.
- **Reproduce:** `uv run bench/run.py && python3 bench/charts.py` regenerates the results and
  these charts.

</details>

## How it works

```mermaid
flowchart LR
  csv["nodes.csv<br/>edges.csv"] -->|"ambitdb import"| file[(".ambit file<br/>memory-mapped")]
  daily["today's export"] -->|"ambitdb sync"| log[("change log")]
  file --> engine["engine<br/>rules → state machines<br/>dated walks"]
  log --> engine
  engine --> cli["CLI and shell"]
  engine --> server["server :7744<br/>binary protocol"]
  server --> apps["your programs"]
```

- **Packed graph.** Things are numbers; each thing's connections sit side by side in memory
  (compressed sparse row), so following a connection is an array read.
- **Dates are integers.** Each connection has a start and end day, so "was it alive on day D?" is
  two comparisons.
- **Rules become state machines.** A walk is breadth-first over (thing, position in the rule),
  which is how "groups, then a role" works and how loops in the data are survived.
- **Diff walks backward.** `diff --to Y` walks back from Y once per day instead of forward from
  every possible start, and a cause is a connection on the path that did not exist on the other day.
- **Open in milliseconds.** A `.ambit` file is the graph written exactly as it sits in memory; it
  is mapped, not parsed. Changes go to a checksummed log with one writer at a time.
- **All cores for bulk work.** `pairs` spreads starts over every core; the output is the same for
  any thread count.

More in the [guide](docs/GUIDE.md#how-it-works).

## How it compares

| If you use | It is great at | AmbitDB is different because |
|---|---|---|
| **SpiceDB, OpenFGA** | Answering "may X do Y on Z?" inside your app, at scale, from a schema you design. | It analyzes access you already have, from the systems you export, including **any past day** and **what changed**. It complements an authorization service; it does not replace one. |
| **Neo4j, Kuzu** | General graph queries in Cypher. | It does one kind of question, with dates on every connection and rules for valid chains, and runs it faster ([benchmarks](#benchmarks)). |
| **PostgreSQL, DuckDB** | Everything relational. | Access chains are recursive queries there, and history means writing date filters into every join. Here it is `at 2026-06-01`. |

## Status

AmbitDB is an **early prototype**, built in the open.

| Works today | Next |
|---|---|
| CSV import, `.ambit` files, change log (`sync`, `apply`, `compact`) | A Rust driver; the Python client on PyPI |
| Query language: `reach`, `paths`, `diff`, `pairs`, `find`, `top`, `exposure`, `chokepoints`, `unused`, `stats`, `list` | Dated attribute changes (`set`) |
| Rules with nested groups, filters, backward steps | Changes through the server |
| Shell, one-shot queries (table, CSV, JSON) | More benchmarks, larger graphs |
| Network server: binary protocol, TLS, tokens, several databases | 1.0: a stable file format and protocol |
| Drivers: [Python](https://github.com/ambitdb/ambitdb-python), [JDBC](https://github.com/ambitdb/ambitdb-jdbc) | |

Versions before 1.0 do not promise a stable file format: re-import from CSV after upgrading.

## Contributing

Issues and pull requests are welcome. To build and test:

```sh
cargo test --release
```

To rerun the benchmarks (needs [uv](https://docs.astral.sh/uv/) and Docker for PostgreSQL and Neo4j):

```sh
uv run bench/run.py && python3 bench/charts.py
```

## License

[Apache-2.0](LICENSE)
