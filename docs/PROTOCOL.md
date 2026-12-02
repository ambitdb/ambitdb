# AmbitDB wire protocol, version 1.1

Status: **version 1.1, implemented** by `ambitdb serve DATA --listen` (`src/server.rs`, with the
bytes in `src/wire.rs`). Tests: `tests/server.rs` and `tests/server_security.rs`.

Version 1.1 added TLS, logging in with a token, and named databases. It only adds fields at the
end of messages, so 1.0 clients and servers keep working with 1.1 ones (section 9).

## In simple words

An AmbitDB server runs on its own and listens on a TCP port (7744 by default). A program connects,
says hello, then sends questions written in the AmbitDB query language
(`reach from alice at 2026-06-01`). For each question the server sends back a table: first the
column names and types, then the rows, then a short "done" message.

Everything travels as small binary messages. Each message starts with one byte that says what it
is and four bytes that say how long it is, so a program always knows where a message ends, and
can skip messages it does not understand.

A server can hold several databases; a program names the one it wants when it says hello. A
server can also ask for a token (a long secret, like a password) and require TLS, so nothing
travels in clear text.

This document is everything needed to write a driver in any language.

## Contents

1. [Connection](#1-connection)
2. [Message framing](#2-message-framing)
3. [Basic types](#3-basic-types)
4. [Starting a session](#4-starting-a-session)
5. [Asking a question](#5-asking-a-question)
6. [Values in rows](#6-values-in-rows)
7. [Errors](#7-errors)
8. [Other messages](#8-other-messages)
9. [Versions and compatibility](#9-versions-and-compatibility)
10. [Limits](#10-limits)
11. [A full example, byte by byte](#11-a-full-example-byte-by-byte)
12. [Not in version 1](#12-not-in-version-1)
13. [Decisions](#13-decisions)

## 1. Connection

- Transport: TCP. Default port **7744**.
- By default the server listens on `127.0.0.1` only. To listen on another address
  (`--listen 0.0.0.0:7744`), the server must have both TLS and users (below), or be started with
  `--insecure`. The data is a map of who can reach what; it must not be open to a whole network.
- **TLS.** A server started with a certificate (`--tls-cert`, `--tls-key`) requires TLS on every
  connection. The client starts the TLS handshake right after connecting, before the opening bytes
  of section 4.1; everything after it, in both directions, travels inside TLS. The server tells
  the two kinds of client apart by the first byte: a TLS handshake starts with `0x16`, an AmbitDB
  opening with `A` (`0x41`). A plain client that reaches a TLS server gets an `Error` with code
  `auth` saying TLS is required. A TLS client that reaches a server without a certificate is
  disconnected during the handshake.
- **Users.** A server started with a users file (`--users`) requires a token in `Hello`
  (section 4.2). Each user may open some or all of the databases.
- **Databases.** A server serves one database, or a folder of them, each with a name. A client
  names one in `Hello`; with an empty name it gets the only one, if there is only one.
- One connection is one session, with one database. Session settings belong to that connection
  only. To use another database, open another connection.
- Many connections can be open at once. The data is read-only for the server, so connections never
  wait on each other.
- Either side may close the connection at any time. A client that wants to close cleanly sends
  `Terminate` first.

## 2. Message framing

Every message, in both directions, after the opening bytes (section 4) has this shape:

| Field | Size | Meaning |
|---|---|---|
| `type` | 1 byte | Which message this is (tables below). |
| `length` | 4 bytes, `u32` | Number of bytes in `body`. Does **not** count `type` or `length`. |
| `body` | `length` bytes | Depends on `type`. |

All numbers are **big-endian** (network order).

A reader that gets a `type` it does not know must skip `length` bytes and go on (see section 9).

### Messages from client to server

| Type | Byte | Name | Section |
|---|---|---|---|
| `H` | `0x48` | Hello | 4 |
| `Q` | `0x51` | Query | 5 |
| `P` | `0x50` | Ping | 8 |
| `X` | `0x58` | Terminate | 8 |

### Messages from server to client

| Type | Byte | Name | Section |
|---|---|---|---|
| `W` | `0x57` | Welcome | 4 |
| `C` | `0x43` | Columns | 5 |
| `R` | `0x52` | Rows | 5 |
| `D` | `0x44` | Done | 5 |
| `E` | `0x45` | Error | 7 |
| `N` | `0x4E` | Notice | 8 |
| `O` | `0x4F` | Pong | 8 |

The letters are chosen so a byte dump is readable.

## 3. Basic types

| Name | Encoding |
|---|---|
| `u8`, `u16`, `u32`, `u64` | Unsigned integer, big-endian. |
| `i32`, `i64` | Signed integer, two's complement, big-endian. |
| `f64` | IEEE 754 double, big-endian. |
| `str` | `u32` byte count, then that many bytes of UTF-8. No terminating zero. |
| `opt str` | `u8` flag: `0` = missing, `1` = present and followed by a `str`. |
| `day` | `i32`: days since 1970-01-01. `2026-06-01` is `20605`. |

## 4. Starting a session

### 4.1 Opening bytes (client)

Right after connecting, the client sends 8 bytes, outside the normal framing:

| Field | Size | Value |
|---|---|---|
| magic | 4 bytes | ASCII `AMBT` (`41 4D 42 54`) |
| major | `u16` | Protocol major version the client speaks: `1` |
| minor | `u16` | Highest minor version the client knows: `1` |

With TLS, these bytes are the first ones sent inside TLS, after the handshake.

If the magic is wrong, the server closes the connection without answering. This stops a stray
HTTP or PostgreSQL client from being misread.

If the server does not support that major version, it sends an `Error` with code `version`
(section 7) and closes. The message names the versions it does support.

### 4.2 Hello (client, `H`)

| Field | Type | Meaning |
|---|---|---|
| `client` | `str` | Driver name and version, for logs: `"ambitdb-python 0.1.0"`. |
| `auth` | `str` | Authentication method: `"none"` or `"token"` (below). |
| `auth_data` | `str` | The token for `"token"`; empty for `"none"`. |
| `database` | `str` | *(1.1)* The database to open, or empty for the only one. A 1.0 client leaves it out. |

| `auth` | When |
|---|---|
| `"none"` | The server has no users file. |
| `"token"` | The server has a users file. `auth_data` is the user's token, as made by `ambitdb user add`: `ambt_` and 64 hex digits. Drivers take it from their password setting. The token alone says who the user is. |

A server with users refuses `"none"`; a server without users refuses `"token"`. A wrong token is
answered after a short pause.

### 4.3 Welcome (server, `W`)

| Field | Type | Meaning |
|---|---|---|
| `minor` | `u16` | Minor version both sides will use: the smaller of the two. |
| `server` | `str` | Server name and version: `"ambitdb 0.2.0"`. |
| `things` | `u64` | Number of things in the open database. |
| `connections` | `u64` | Number of connections (edges) in the open database. |
| `rules` | `opt str` | The rule file the session starts with, if any. |
| `warning` | `opt str` | A problem worth showing the user, such as a damaged change log. |
| `database` | `str` | *(1.1)* The name of the database this session uses. |
| `user` | `opt str` | *(1.1)* The user the token belongs to; missing when the server has no users. |

A 1.1 server sends the last two fields to every client; a 1.0 client ignores them (section 9). A
client reads them when `minor` is 1 or more, and skips anything after the fields of that version.

Instead of `Welcome`, the server sends one `Error` and closes the connection when:

- TLS is required but the client did not use it (code `auth`);
- `auth` is not accepted, or the token is wrong (code `auth`);
- the database does not exist, or no name was given and there are several (code `not_found`; the
  message lists the names);
- the user may not open that database (code `auth`).

After `Welcome`, the client may send queries.

## 5. Asking a question

### 5.1 Query (client, `Q`)

| Field | Type | Meaning |
|---|---|---|
| `id` | `u32` | Chosen by the client. Every answer message for this query carries the same `id`. |
| `text` | `str` | One query in the AmbitDB query language, for example `reach from $1 at $2`. No line breaks. |
| `count` | `u16` | Number of parameters. |
| then, `count` times: `param` | `str` | Parameter values, in order: `$1` is the first. |

The query language itself is described in `src/query.rs` and the README. This protocol does not
change it: anything `ambitdb shell` accepts, a `Query` accepts, with two exceptions below.

**Parameters.** Drivers should never paste user input into `text`. Write `$1`, `$2`, ... where a
name, day or number goes, and send the values as parameters:

```
text:   reach from $1 at $2
params: ["O'Brien laptop", "2026-06-01"]
```

The server replaces each `$N` that stands alone as a word, outside quotes, with parameter N in
double quotes (any `"` inside it doubled). A quoted word is always read as a value, never as a
query word, so a parameter cannot change what the query does. It is an error to use `$N` without
sending parameter N, or to send a parameter the text does not use.

**Commands that differ over the network.**

- `use rules "FILE"` is refused (error `invalid`). Over the network it would let any client make
  the server read any file. The server's rules are set when it starts (`--rules`); a query can
  still pick one of them with `rule NAME`.
- `databases` is a server command: it answers a table of the databases this user may open, with
  columns `name` (text), `things` (int), `connections` (int) and `current` (text, `"yes"` for
  this session's database). *(1.1)*
- `reload` is a server command: it opens this session's database file again (with its change log)
  and makes it the data for every connection to that database. It answers with `Done` and a note
  such as `reloaded acme: 475000 things, 1093522 connections`. Other connections to it move to the
  new data at their next query, and receive a `Notice` just before that query's answer. Queries already running
  finish on the old data. If the file cannot be opened, the server keeps the old data and answers
  with an `Error`. The server never reloads on its own.

### 5.2 The answer

The server answers every `Query` with exactly one of these sequences:

```
Columns, Rows*, Done        a table (Rows may be absent when there are no rows)
Done                        a query with no table, such as "use rules ..."
Error                       the query failed before any row was sent
Columns, Rows*, Error       the query failed part way; the Error ends the answer
```

A client knows an answer is complete when it reads `Done` or `Error` with that query's `id`.

**Columns (`C`)**

| Field | Type | Meaning |
|---|---|---|
| `id` | `u32` | The query's id. |
| `count` | `u16` | Number of columns. |
| then, `count` times: | | |
| `name` | `str` | Column name: `id`, `name`, `type`, `path`, ... |
| `kind` | `u8` | `1` = text, `2` = int, `3` = date. |

**Rows (`R`)**

Rows come in batches, so a query with millions of rows (`pairs`) does not send millions of
messages.

| Field | Type | Meaning |
|---|---|---|
| `id` | `u32` | The query's id. |
| `count` | `u32` | Number of rows in this batch. |
| then, `count` times: one row | | Each row holds one value per column, in column order (section 6). |

The server picks the batch size. It keeps each `Rows` message under 1 MiB, except that a single
row is never split.

**Done (`D`)**

| Field | Type | Meaning |
|---|---|---|
| `id` | `u32` | The query's id. |
| `rows` | `u64` | Total rows sent for this query. |
| `note` | `opt str` | A one-line summary for people: `"CI deploy key reaches 4 things"`. |
| `server_ms` | `f64` | Time the server spent on the query, in milliseconds. |

### 5.3 Many queries on one connection

A client may send the next `Query` before the previous answer has arrived (pipelining). In
version 1 the server answers queries **in the order it received them**, one at a time per
connection. The `id` lets a driver check that each answer matches the query it expects, and leaves
room for later versions to answer out of order.

A client that wants several queries answered at the same time opens several connections.

## 6. Values in rows

Each value starts with a `u8` tag:

| Tag | Meaning | Followed by |
|---|---|---|
| `0` | null (no value) | nothing |
| `1` | text | `str` |
| `2` | int | `i64` |
| `3` | date | `day` (`i32`) |

A non-null value's tag always matches its column's `kind`. The tag is still sent on every value,
so a driver can read a row without looking back at the columns, and a later version can add
columns that hold more than one kind.

## 7. Errors

**Error (`E`)**

| Field | Type | Meaning |
|---|---|---|
| `id` | `u32` | The query's id, or `0` for an error not tied to a query. |
| `code` | `str` | A stable code a program can check (list below). |
| `message` | `str` | A sentence for people. Its wording can change between releases. |

| Code | When | Connection after it |
|---|---|---|
| `syntax` | The query text cannot be parsed. | stays open |
| `not_found` | A named thing, rule, file or database does not exist. In reply to `Hello`, the connection is closed. | stays open |
| `invalid` | The query parses but cannot run, such as `--since` after `--until`. | stays open |
| `too_large` | A message is over the limits in section 10. | closed |
| `protocol` | A message is malformed, or arrives at the wrong time. | closed |
| `version` | The client's major version is not supported. | closed |
| `auth` | TLS is required, the `auth` method or token is not accepted, or the user may not open the database. | closed |
| `internal` | A bug or an I/O failure in the server. | stays open if possible |

When the server closes the connection after an error, it sends the `Error` first.

Ids for codes are kept forever. New codes may be added in minor versions; a driver must treat an
unknown code like `internal`.

## 8. Other messages

**Ping (`P`, client) and Pong (`O`, server)**

| Field | Type | Meaning |
|---|---|---|
| `token` | `u64` | Any number. The `Pong` returns it unchanged. |

Drivers use them to check that an idle connection still works. A `Pong` is sent in order, after the
answers to any queries sent before the `Ping`.

**Terminate (`X`, client)**: empty body. The server closes the connection. Queries still running
on it are stopped.

**Notice (`N`, server)**: something worth telling the user that is not an answer to a query, such
as "the database was reloaded". A driver may log it or ignore it.

| Field | Type | Meaning |
|---|---|---|
| `message` | `str` | A sentence for people. |

## 9. Versions and compatibility

- The **major** version changes only when old drivers would break. A server may support several
  major versions at once.
- The **minor** version adds things old drivers can safely ignore:
  - new message types (a reader skips any type it does not know, using `length`),
  - new fields **at the end** of an existing message (a reader skips the bytes after the fields it
    knows, using `length`),
  - new error codes, column kinds or value tags.
- A server never sends a new column kind or value tag to a client that announced a lower minor
  version.

These rules let the server and drivers be upgraded at different times.

## 10. Limits

| Limit | Value | When it is broken |
|---|---|---|
| One message from the client | 1 MiB | `Error` `too_large`, connection closed |
| One `Rows` message from the server | 1 MiB, or one row if a single row is bigger | — |
| Length of a query's text | 64 KiB | `Error` `too_large`, connection closed |

A driver must accept any server message up to 64 MiB.

## 11. A full example, byte by byte

A client asks `reach from k1` on a database where key `k1` reaches one role. Spaces separate
fields; numbers are hex.

```
client  41 4D 42 54  00 01  00 00                      opening: "AMBT", major 1, minor 0
client  48  00 00 00 1E                                Hello, body 30 bytes
            00 00 00 0E  "ambitdb-py 0.1"              client (14 bytes)
            00 00 00 04  "none"                        auth
            00 00 00 00                                auth_data (empty)
server  57  00 00 00 25                                Welcome, body 37 bytes
            00 00                                      minor 0
            00 00 00 0D  "ambitdb 0.2.0"               server
            00 00 00 00 00 00 00 0B                    things: 11
            00 00 00 00 00 00 00 0A                    connections: 10
            00                                         rules: missing
            00                                         warning: missing
client  51  00 00 00 17                                Query, body 23 bytes
            00 00 00 01                                id 1
            00 00 00 0D  "reach from k1"               text
            00 00                                      0 parameters
server  43  00 00 00 16                                Columns, body 22 bytes
            00 00 00 01                                id 1
            00 02                                      2 columns
            00 00 00 02  "id"         01               id: text
            00 00 00 04  "name"       01               name: text
server  52  00 00 00 23                                Rows, body 35 bytes
            00 00 00 01                                id 1
            00 00 00 01                                1 row
            01  00 00 00 06  "deploy"                  text "deploy"
            01  00 00 00 0B  "Deploy role"             text "Deploy role"
server  44  00 00 00 2C                                Done, body 44 bytes
            00 00 00 01                                id 1
            00 00 00 00 00 00 00 01                    1 row
            01  00 00 00 13  "k1 reaches 1 things"     note
            3F CA E1 47 AE 14 7A E1                    server_ms: 0.21
client  58  00 00 00 00                                Terminate
```

The lengths above are exact. The first implementation will include this exchange as a test.

### 11.1 The same start in version 1.1

A 1.1 client opening the database `acme` with a token (shortened here: real tokens are `ambt_`
and 64 hex digits). Over TLS, these bytes travel inside the TLS session.

```
client  41 4D 42 54  00 01  00 01                      opening: "AMBT", major 1, minor 1
client  48  00 00 00 33                                Hello, body 51 bytes
            00 00 00 0E  "ambitdb-py 0.1"              client (14 bytes)
            00 00 00 05  "token"                       auth
            00 00 00 0C  "ambt_example"                auth_data: the token
            00 00 00 04  "acme"                        database
server  57  00 00 00 35                                Welcome, body 53 bytes
            00 01                                      minor 1
            00 00 00 0D  "ambitdb 0.2.0"               server
            00 00 00 00 00 00 00 0B                    things: 11
            00 00 00 00 00 00 00 0A                    connections: 10
            00                                         rules: missing
            00                                         warning: missing
            00 00 00 04  "acme"                        database
            01  00 00 00 03  "nir"                     user
```

## 12. Not in version 1.1

Each of these can be added later without breaking version 1 drivers:

- **Roles beyond database lists**, such as a user who may not `reload`.
- **Client certificates** (mutual TLS), and logging in through an identity provider.
- **Switching database on an open connection.** Today a connection keeps the database it named
  in `Hello`.
- **Cancelling a running query.** Needs a `Cancel` message and per-query work on the server.
- **Answers out of order** on one connection. The `id` field already allows it.
- **Changes through the server** (`sync`, `apply`). Today changes go through the CLI and the
  change log; the server would need to see them and send a `Notice`.

## 13. Decisions

Settled before version 1 was built:

1. **Port 7744** by default.
2. **Reloading only when told to**, with the `reload` command (section 5.1). The server never
   watches the file.
3. **`ambitdb serve DB` without `--listen` keeps the JSON-lines protocol** on standard input and
   output, for scripts and tests. The network server is `ambitdb serve DB --listen [ADDRESS]`.
4. **Parameters are in version 1** (`$1`, `$2`, ...; section 5.1).
5. **The first Python driver is pure Python.**

Settled for version 1.1:

6. **Tokens, not passwords.** A token is 32 random bytes made by the server's tool, so it cannot
   be weak or reused from elsewhere, and the server stores only its SHA-256. Drivers send it in
   their password setting.
7. **TLS on the same port**, told apart by the first byte, and **required whenever the server has
   a certificate**. There is no mode where some clients use TLS and others do not.
8. **A network address needs TLS and users**; `--insecure` is the explicit way out.
9. **The database is chosen in `Hello`**, like the database name in a PostgreSQL connection.
