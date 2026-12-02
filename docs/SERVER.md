# Running the AmbitDB server

`ambitdb serve DATA --listen` runs AmbitDB as a database server that programs connect to over TCP:
the JDBC driver (DataGrip, DBeaver, BI tools), and any driver written from
[`PROTOCOL.md`](PROTOCOL.md).

## On your own machine

```
ambitdb serve company.ambit --rules rules.toml --listen
```

This listens on `127.0.0.1:7744`. Only programs on the same machine can connect, so it needs no
login and no TLS.

## Several databases

Give a folder instead of a file. Every `NAME.ambit` in it is served as the database `NAME`:

```
data/
  acme.ambit
  globex.ambit
  globex.rules.toml     # globex's own rules; acme uses --rules
```

```
ambitdb serve data/ --rules rules.toml --listen
```

A client names the database it wants (`jdbc:ambitdb://localhost:7744/acme`). The query `databases`
lists the ones you may open. A file added to the folder later is found the first time a client
asks for it, without a restart.

## Users and tokens

```
ambitdb user add users.toml --name nir                       # may open every database
ambitdb user add users.toml --name ci --database acme        # may open acme only
ambitdb user list users.toml
ambitdb user remove users.toml --name ci
```

`user add` prints a token like `ambt_3f9c…` **once**. Give it to the user; drivers take it as the
password. The file keeps only a SHA-256 of each token, so it reveals nothing if it leaks. Keep it
readable by the server's account only (`user add` makes it so on macOS and Linux).

```
ambitdb serve data/ --listen --users users.toml
```

A running server reads the users file when it starts: restart it after adding or removing users.

## TLS

With a certificate and key, every connection must use TLS:

```
ambitdb serve data/ --listen --tls-cert cert.pem --tls-key key.pem
```

Use a certificate from your certificate authority for the host name clients connect to. For tests
and private networks, make a self-signed one:

```
ambitdb tls self-signed --out certs/ --host ambit.internal --host 10.0.0.5
```

Clients must then be told to trust `certs/cert.pem` (in the JDBC driver: `tls=true` and
`tlsCaFile=certs/cert.pem`). Without `--host`, the certificate is for `localhost` and `127.0.0.1`.

## Listening on the network

The data is a map of who can reach what: exactly what an attacker wants. So the server refuses to
listen on anything but a loopback address unless it has **both** users and TLS:

```
ambitdb serve data/ --listen 0.0.0.0:7744 \
    --users users.toml --tls-cert cert.pem --tls-key key.pem
```

`--insecure` turns this check off. The server then says `INSECURE` when it starts, and anyone who
can reach the port can read every database.

## What the server never does

- It never changes data. Changes go through `ambitdb sync` and `ambitdb apply`; send `reload` to
  make a running server see them.
- It never stores or logs tokens. Its log names the user and database of each connection.
- `use rules` is refused over the network, so a client cannot make the server read a file.
