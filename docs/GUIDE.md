# AmbitDB guide

Everything AmbitDB does, command by command. For an overview, see the [README](../README.md).

## Data

AmbitDB runs on a `.ambit` file. You build one from CSV with `import`:

```
$ ambitdb import tests/fixtures/company --out company.ambit
$ ambitdb reach company.ambit --from "CI deploy key"
```

Every command also accepts a CSV folder directly, which is handy for small data.

## Asking questions

`ambitdb shell` opens a database once and answers questions as they come:

```
$ ambitdb shell company.ambit
ambitdb> reach from "CI deploy key" at 2026-11-10
id      name          type    rules
──────  ────────────  ──────  ─────
deploy  Deploy role   role    any
build   Build server  server  any
(2 rows, 0.1 ms) CI deploy key reaches 2 things on 2026-11-10
ambitdb> paths from key to db
ambitdb> diff since 2026-11-10 to "Customer database"
```

The query language has a handful of commands. Words can be in any case and in any order after
the command; names with spaces go in quotes; `--` starts a comment.

| Query | Answer |
|---|---|
| `reach from X [at DAY] [why] [rule R]` | Everything X can reach. `why` adds one path to each. |
| `paths from X to Y [at DAY] [rule R]` | One shortest path, one row per step, with the dates of each connection. |
| `diff since DAY [until DAY] from X` | What X gained and lost access to, with causes. |
| `diff since DAY [until DAY] to Y [limit N]` | Which things gained or lost a path to Y. |
| `pairs [count] [at DAY] [limit N] [rule R]` | Every (start, end) pair the rules allow. |
| `top identities [by reach\|depth] [type T] [at DAY] [rule R] [limit N]` | Identities ranked by how many things they reach (their blast radius), or by the length of their longest path (the most indirect access). Default: top 20 by reach. |
| `top targets [type T] [at DAY] [rule R] [limit N]` | Things ranked by how many identities can reach them, and that number as a share of all identities: the most exposed. |
| `exposure of X [by type\|ATTR] [at DAY] [rule R]` | How many identities can reach X, and that share of all identities, grouped by type (the default), by `name`, or by any attribute: "which vendors' identities can reach the payments database". Identities without the attribute are grouped as `(none)`. |
| `chokepoints [TYPE] [to SELECTOR] [at DAY] [rule R] [limit N]` | The groups, roles and other things in the middle of paths, ranked by how much access would be lost if each one were removed: `access lost` counts (identity, target) pairs with no other path left, `identities` counts the identities that lose something. `TYPE` ranks only things of that type; `to` counts only access to matching targets ("which group to remove so fewer identities reach the database"). The numbers are exact: the busiest candidates are walked again without each one. |
| `unused [KIND] [days N] [to SELECTOR] [at DAY] [rule R] [limit N]` | Connections that are alive but were not used for N days (default 90) before `at` (default today), ranked by the access lost if each one were removed: unused access that is safe and worthwhile to take away. Needs a `last_used` column in `edges.csv` (YYYY-MM-DD, or `never`); connections without one are not tracked and never listed. |
| `find from SELECTOR to SELECTOR [at DAY] [rule R] [limit N] [why] [count]` | Every path from one group of things to another: "which public keys reach a database", "which AWS keys reach anything named admin". A SELECTOR is a name or id, or `type T` with `where` conditions joined by `and`: `attr=value`, `attr!=value`, or `attr~value` (contains, any case). `name` and `id` work as attributes. An empty selector means anything. |
| `list things TYPE [limit N]` / `list connections KIND [at DAY] [limit N]` | The things of one type, or the connections of one kind. |
| `stats` | Counts of things and connections by type and kind. |
| `use rules "FILE"` / `use rules none` | Rules for the queries that follow. |

Every answer is a table. `ambitdb query company.ambit "reach from key" --format csv` runs one query
and prints it as a table, CSV or JSON.

## Running a server

`ambitdb serve company.ambit --listen` runs AmbitDB as a database server on `127.0.0.1:7744`.
Programs connect over TCP and speak AmbitDB's binary protocol, described in
[PROTOCOL.md](PROTOCOL.md). The database is opened once and shared by every connection; send
`reload` to pick up a new file or new changes.

Without `--listen`, `ambitdb serve company.ambit` answers queries on standard input as JSON lines,
which is handy for scripts and tests; that format is described in `src/output.rs`.

## Keeping it up to date

History builds up by itself if you record the current state every day:

```
$ ambitdb sync company.ambit today/ --day 2026-12-05
Recorded 1 new things, 1 new connections, 1 ended connections for 2026-12-05.
```

`today/` holds a full copy of the current `nodes.csv` and `edges.csv`. AmbitDB compares it with
what is open in the database: new things are added, new connections start on that day, and
connections that are gone end on that day. Add `--dry-run` to see the changes first.

For changes you know as events, `apply` takes a CSV with an `op` column:

```csv
op,id,type,name,from,to,kind,day
add,k9,key,Spare key,,,,
connect,,,,k9,admin,uses,2026-12-01
disconnect,,,,k9,admin,uses,2026-12-03
```

Changes go into a change log next to the file (`company.ambit.log`) and are visible to every
command straight away. `ambitdb compact company.ambit` folds the log into a new file. There are no
snapshots to manage: every connection carries its own start and end days, so one file holds the
whole history.

## Data files

A data folder holds two CSV files.

**`nodes.csv`**: `id` and `type` are required, `name` is optional. Any other column is an attribute.

```csv
id,type,name,exposure
key,key,CI deploy key,public
deploy,role,Deploy role,
```

**`edges.csv`**: `from`, `to` and `kind` are required. `start` and `end` (YYYY-MM-DD) are optional:
an empty `start` means "always", an empty `end` means "still true", and `end` is the first day the
connection no longer exists. Any other column is an attribute.

```csv
from,to,kind,start,end
key,deploy,uses,2026-11-03,
eng,admin,temporary admin,2026-11-10,2026-11-24
```

A `last_used` column (YYYY-MM-DD, or `never`) records when a connection was last used, for the
`unused` query; leave it empty for connections whose use is not tracked.

Connections whose ends are not known things are skipped, and the count is reported.

## Rules

Without a rule file, a walk follows any connection forward, any number of times. A rule file
(TOML) says which chains count. Each rule has a start filter and a list of steps:

```toml
[[rule]]
name = "through-a-role"
start = { type = ["key", "person"] }

  [[rule.step]]              # zero or more group memberships
  kind = "member of"
  to = "group"
  repeat = { min = 0 }

  [[rule.step]]              # then a role
  to = "role"

  [[rule.step]]              # then anything the role reaches
  repeat = { min = 0 }
```

A step can set:

| Field | Meaning |
|---|---|
| `kind` | Connection kind, or a list of kinds. Any kind if missing. |
| `dir` | `"out"` follows the arrow (default), `"in"` walks it backward. |
| `to` | Type, or list of types, of the thing the step arrives at. |
| `where` | Conditions on the connection's attributes. |
| `to_where` | Conditions on the arrived-at thing's attributes. |
| `repeat` | `{ min = 0 }`, `{ min = 1, max = 10 }` and so on. No `max` means no limit. |

A condition is either a value (`{ is_creator = "true" }`) or one of
`{ equals = "x" }`, `{ not = "x" }` and `{ contains = "x" }` (the attribute is a list separated by
`,` or `|`). A missing attribute never equals anything, so it passes a `not` test.

## Commands

| Command | What it does |
|---|---|
| `reach DATA --from X [--why]` | Everything X can reach. `--why` shows one path to each. |
| `paths DATA --from X --to Y` | One shortest path from X to Y. |
| `diff DATA --since D1 [--until D2] --from X` | What X gained and lost access to, with one path and its causes each. |
| `diff DATA --since D1 [--until D2] --to Y` | Which things gained or lost a path to Y. Add `--from X` for one pair. |
| `pairs DATA --rules FILE [--out FILE]` | Every (start, end) pair from every allowed start, as CSV. |
| `import DIR --out FILE.ambit` | Reads a CSV folder and writes a `.ambit` file. |
| `sync FILE.ambit DIR [--day D] [--dry-run]` | Records today's state: starts new connections, ends missing ones. |
| `apply FILE.ambit CHANGES.csv [--day D]` | Records explicit changes (`add`, `connect`, `disconnect`). |
| `compact FILE.ambit` | Folds the change log into a new `.ambit` file. |
| `stats DATA` | Counts of things and connections. |
| `shell DATA [--rules FILE]` | Interactive prompt for the query language. |
| `query DATA "QUERY" [--format table\|csv\|json]` | Runs one query. |
| `serve DATA [--rules FILE] [--listen [ADDR]]` | Runs a server: on TCP with `--listen` (default `127.0.0.1:7744`), otherwise JSON lines on standard input. |
| `generate DIR --people N` | Writes a made-up company of any size, with its rules. |

`DATA` is a `.ambit` file or a CSV folder. `reach`, `paths` and `pairs` also take `--at YYYY-MM-DD`, `--rules FILE` and `--rule NAME`.

## How it works

- Things get numbers. Each thing's outgoing and incoming connections sit side by side in memory
  (compressed sparse row), so following a connection is an array read.
- Each rule becomes a small state machine. The walk is breadth-first over (thing, position in the
  rule), which is how a rule like "groups, then a role" works and how loops in the data are survived.
- Every connection has a start and end day, so a date check is two integer comparisons.
- `diff --to Y` walks backward from Y once per day, using each rule's state machine turned
  around, instead of walking forward from every possible start. A cause is a connection on the
  example path that did not exist on the other day.
- A `.ambit` file is the packed graph written exactly as it sits in memory. Opening one maps it
  into memory without reading or parsing it, so it opens in milliseconds at any size and only
  the parts a query touches are loaded from disk.
- Changes are appended to a log with a checksum per record, so a write cut short by a crash is
  detected and ignored. A batch is checked in full before anything is written, and a lock file
  allows one writer at a time. Opening a file replays its log into a small in-memory layer on top
  of the mapped file.
- `pairs` spreads starting points over all CPU cores; the output is the same for any thread count.

