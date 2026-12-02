# Running AmbitDB in production

> [!IMPORTANT]
> The data is a map of who can reach what. A server that other machines can reach must ask for a
> token and use TLS; the server refuses to listen on a network address without both, unless it is
> given `--insecure`. Users, tokens, TLS and serving several databases are explained in
> [SERVER.md](SERVER.md).

## The shape of a deployment

```mermaid
flowchart LR
  exports["nightly exports<br/>(nodes.csv, edges.csv)"] -->|"ambitdb sync"| data[("company.ambit<br/>+ change log")]
  data --> server["ambitdb serve --listen<br/>port 7744"]
  apps["your programs"] -->|"binary protocol"| server
```

1. **One server** keeps the database open and answers programs on port 7744.
2. **A nightly job** records the current state with `ambitdb sync`. New connections start that
   day, missing ones end that day, so history builds up by itself.
3. **The server picks up the new data** when it is told to (`reload`) or restarted. It never
   reloads on its own, so answers do not change in the middle of someone's work.

## Install

### Docker

The image is `ghcr.io/ambitdb/ambitdb` (Linux, amd64 and arm64), built from
[`Dockerfile`](../Dockerfile): the `ambitdb` binary on a distroless base, running as a non-root
user, with `/data` as its working directory.

```sh
# Build a database from CSV once.
docker run --rm -v "$PWD/data:/data" ghcr.io/ambitdb/ambitdb import /data/export --out /data/company.ambit

# Serve it on this machine only. Inside the container the server must listen on 0.0.0.0, and
# -p keeps the port on 127.0.0.1, so --insecure (no token, no TLS) is safe here.
docker run -d --name ambitdb --restart unless-stopped \
  -v "$PWD/data:/data" -p 127.0.0.1:7744:7744 \
  ghcr.io/ambitdb/ambitdb serve /data/company.ambit --rules /data/rules.toml --listen 0.0.0.0:7744 --insecure
```

To serve other machines, give the server users and a certificate, kept in `/data` next to the
databases. `serve /data/dbs` serves every `NAME.ambit` in that folder as the database `NAME`:

```sh
# Once: a user with a token (printed once), and a certificate (or use your CA's).
docker run --rm -v "$PWD/data:/data" ghcr.io/ambitdb/ambitdb user add /data/users.toml --name app
docker run --rm -v "$PWD/data:/data" ghcr.io/ambitdb/ambitdb tls self-signed --out /data/certs --host ambit.internal

docker run -d --name ambitdb --restart unless-stopped \
  -v "$PWD/data:/data" -p 7744:7744 \
  ghcr.io/ambitdb/ambitdb serve /data/dbs --rules /data/rules.toml --listen 0.0.0.0:7744 \
  --users /data/users.toml --tls-cert /data/certs/cert.pem --tls-key /data/certs/key.pem
```

With Docker Compose:

```yaml
services:
  ambitdb:
    image: ghcr.io/ambitdb/ambitdb:0.1
    # Local only (see ports below); for other machines add --users and --tls-cert/--tls-key instead.
    command: ["serve", "/data/company.ambit", "--rules", "/data/rules.toml", "--listen", "0.0.0.0:7744", "--insecure"]
    volumes:
      - ./data:/data
    ports:
      - "127.0.0.1:7744:7744"
    restart: unless-stopped
```

The container runs as user `65532`. `serve` only reads `/data`; `import`, `sync`, `apply` and
`compact` also write there, so that folder must be writable by that user.

### Binaries

Every [release](https://github.com/ambitdb/ambitdb/releases) has a single-file binary for Linux
(x86_64 and arm64, static, any distribution), macOS (Apple silicon and Intel) and Windows, with a
`SHA256SUMS` file. Download, check, unpack, run:

```sh
curl -LO https://github.com/ambitdb/ambitdb/releases/download/v0.1.0/ambitdb-v0.1.0-x86_64-unknown-linux-musl.tar.gz
curl -LO https://github.com/ambitdb/ambitdb/releases/download/v0.1.0/SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
tar xzf ambitdb-v0.1.0-x86_64-unknown-linux-musl.tar.gz
./ambitdb-v0.1.0-x86_64-unknown-linux-musl/ambitdb --version
```

### From source

```sh
cargo install --locked --git https://github.com/ambitdb/ambitdb
```

## Run it as a service (Linux, without Docker)

`/etc/systemd/system/ambitdb.service`:

```ini
[Unit]
Description=AmbitDB
After=network.target

[Service]
User=ambitdb
ExecStart=/usr/local/bin/ambitdb serve /var/lib/ambitdb/company.ambit --rules /var/lib/ambitdb/rules.toml --listen 127.0.0.1:7744
Restart=on-failure
# The server only needs to read its data.
ProtectSystem=strict
ReadOnlyPaths=/var/lib/ambitdb
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
```

```sh
sudo useradd --system --home /var/lib/ambitdb ambitdb
sudo systemctl enable --now ambitdb
journalctl -u ambitdb -f      # the server logs one line per event to standard error
```

## Keeping the data fresh

Run this once a day, after your exports land in `export/` (a full copy of the current
`nodes.csv` and `edges.csv`):

```sh
ambitdb sync /var/lib/ambitdb/company.ambit /var/lib/ambitdb/export --day "$(date +%F)"
```

`sync` appends to the change log next to the file (`company.ambit.log`). Only one writer runs at a
time: a writer holds `company.ambit.lock`, and a second writer stops at once with a clear message
instead of waiting. If a writer is killed, its lock file stays behind; delete it once you are sure
nothing is writing. Readers, including the server, never take the lock.

Then make the server use the new data. Either:

- **send `reload`** from any connected program. The server opens the file again, every connection
  moves to the new data at its next query, and queries already running finish on the old data; or
- **restart the server** (`systemctl restart ambitdb`, `docker restart ambitdb`). It takes
  milliseconds, because opening a `.ambit` file maps it without reading it.

Every so often, fold the log into the file so it stays fast to open:

```sh
ambitdb compact /var/lib/ambitdb/company.ambit
```

## Backups

The database is two files: `company.ambit` and, if it exists, `company.ambit.log`. Copy both while
no `sync`, `apply` or `compact` is running (for example, right after the nightly job). Your source
CSVs are a second backup: before 1.0 the file format can change between versions, and re-importing
from CSV is the upgrade path.

## Checking it is alive

There is no health endpoint yet. A TCP check on port 7744 tells you the server is listening; a
full check connects, sends a `Ping`, and expects a `Pong` (see
[the protocol](PROTOCOL.md#8-other-messages)).

## Limits today

| Not yet | Workaround |
|---|---|
| Roles beyond "which databases" | Give read-only programs their own server, or their own users limited to some databases. |
| Writes through the server | Run `sync`, `apply` and `compact` next to the file, then `reload`. |
| Health endpoint and metrics | TCP check or Ping/Pong; the log on standard error. |
| More than one server for the same data | Run one server per file; copy the file to scale reads. |
