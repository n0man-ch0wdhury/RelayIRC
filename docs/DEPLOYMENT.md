# Deployment

Use TLS for any server that others can reach. Without it, anyone on the way can read the conversations, and
accounts are not offered, so history, channel registration and server operators are not available either.

Every option can be given on the command line or in the environment: `--tls-bind` is `RELAYIRC_TLS_BIND`.
See `relayirc-server --help`.

## systemd

`deploy/` holds a service that runs the server as its own user with access to nothing but its data.
As root:

```sh
install -m 755 relayirc-server /usr/local/bin/
useradd --system --home-dir /var/lib/relayirc --shell /usr/sbin/nologin relayirc
install -d -m 750 -g relayirc /etc/relayirc /etc/relayirc/tls
install -m 640 -g relayirc deploy/relayirc.env /etc/relayirc/
install -m 644 deploy/relayirc.service /etc/systemd/system/

# Set the names and the certificate:
editor /etc/relayirc/relayirc.env

systemctl daemon-reload
systemctl enable --now relayirc
journalctl -u relayirc
```

The TLS port is 6697. Open it in the firewall.

Run administrative commands as the same user, so that the database stays accessible to the server:

```sh
sudo -u relayirc relayirc-server --db /var/lib/relayirc/irc.db set-password alice
```

### Insisting on TLS

With `--sts 30`, the server tells clients that support it (IRCv3 strict transport security) to switch to TLS,
and to accept nothing else for 30 days, counted from their last visit. Use it only if

- the certificate is from an authority that clients trust, for the name they connect to, and will be renewed
  in time: otherwise they **cannot connect at all** until the time is over,
- the TLS port is open. If clients see another one than in `--tls-bind`, as behind Docker, add `--sts-port`.

Start with `--sts 1`. To go back, run with `--sts 0` for as long as you had announced, still with TLS.

## Docker

`deploy/compose.yaml` runs the published image, or one built from this repository. Put `cert.pem` and
`key.pem` in `deploy/tls/`, readable by user 65532, and set the names in the file:

```sh
docker compose -f deploy/compose.yaml up -d
docker compose -f deploy/compose.yaml exec relayirc relayirc-server set-password alice
```

The second line shows how to reset a password.

The container sees only what Docker's network passes on. With some setups, such as rootless Docker, all
clients seem to come from one address. Then a `/kline` by address would affect everyone, as would the
limit on login attempts. Check with `/whois`, and use `network_mode: host` if necessary.

## WebSocket behind nginx

The web server handles TLS, and passes connections on to a port that only it can reach:

```sh
RELAYIRC_WS_BIND=127.0.0.1:8067
RELAYIRC_WS_ORIGIN=https://chat.example.org
RELAYIRC_WS_PROXY=127.0.0.1
```

```nginx
location /irc {
    proxy_pass http://127.0.0.1:8067;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    # For shared images: at least --image-size.
    client_max_body_size 5m;
    # Longer than --ping-interval, after which the server sends something.
    proxy_read_timeout 120s;
}
```

To let people share images from the terminal client too, set `--web-url` to the address that browsers use, with
the path if there is one. Clients started with `--tls-ca` trust only those certificates there as well.

Clients then connect to `wss://chat.example.org/irc`.

To offer the web client as well, add `RELAYIRC_WEB_CLIENT=true`, and use `location /` in place of
`location /irc`. For a page under a path, end both with a slash: `location /irc/` with
`proxy_pass http://127.0.0.1:8067/;`. `RELAYIRC_WS_ORIGIN` is required here even for the server's own page.

`RELAYIRC_WS_PROXY` matters. Without it, all these users would share the proxy's address, so a ban would
hit everyone. The server then logs a warning and offers no accounts to them. Name only proxies that you
control, because the server believes whatever addresses they report.

## Monitoring

With `--metrics-bind 127.0.0.1:9667`, the server answers `http://127.0.0.1:9667/metrics` in the format of
[Prometheus](https://prometheus.io):

```yaml
rule_files: [prometheus-rules.yaml]
scrape_configs:
  - job_name: relayirc
    static_configs:
      - targets: ["127.0.0.1:9667"]
```

[`deploy/prometheus-rules.yaml`](../deploy/prometheus-rules.yaml) has alerts for a server that is down,
nearly full, overloaded, unable to save, or under password guessing.

| Metric | |
|---|---|
| `relayirc_clients{state}`, `relayirc_max_clients` | Connected now, `registered` or still `registering`, and the limit |
| `relayirc_channels`, `relayirc_history_messages` | Channels, and messages kept |
| `relayirc_queued_events` | Waiting to be handled. Normally near 0; at 1024, clients are made to wait |
| `relayirc_connections_total{transport}` | `tcp`, `tls`, `ws` or `wss` |
| `relayirc_disconnections_total{reason}` | Such as `quit`, `ping_timeout` or `sendq_exceeded`, for clients too slow to keep up |
| `relayirc_refused_connections_total`, `relayirc_failed_handshakes_total` | Server full; TLS or WebSocket failed |
| `relayirc_messages_total`, `relayirc_deliveries_total` | Messages sent, and lines passed on to clients |
| `relayirc_commands_total`, `relayirc_throttled_total` | Lines received, and those delayed by `--rate` |
| `relayirc_logins_total{result}`, `relayirc_accounts_created_total` | Accounts |
| `relayirc_lost_writes_total` | Changes not saved to the database. Should stay 0 |

Counters start again at 0 with the server. Nothing identifies users or channels, but there is no password
either, so keep the port private. In Docker, use `0.0.0.0:9667` and do not publish the port; Prometheus can
reach it over a shared network.

## Certificates

With [certbot](https://certbot.eff.org), copy each new certificate to where the server can read it and
reload. Save this as `/etc/letsencrypt/renewal-hooks/deploy/relayirc`, make it executable, and run it once
by hand with `RENEWED_LINEAGE=/etc/letsencrypt/live/irc.example.org`:

```sh
#!/bin/sh
set -e
install -m 640 -g relayirc "$RENEWED_LINEAGE/fullchain.pem" /etc/relayirc/tls/cert.pem
install -m 640 -g relayirc "$RENEWED_LINEAGE/privkey.pem" /etc/relayirc/tls/key.pem
systemctl try-reload-or-restart relayirc
```

Reloading sends `SIGHUP`. Connected clients stay connected, and new connections get the new certificate. If
the files are unusable, the log says so and the old certificate stays in use. For Docker, replace the
files and run `docker compose -f deploy/compose.yaml kill -s HUP relayirc`.

## The first server operator

Start the server, connect, and `/register` an account. Then set `RELAYIRC_OPERATOR` to its name and
restart.

## Backups

The data directory holds `irc.db` and `irc.db.key`. While the server runs, copy the database with SQLite
rather than `cp`, which can miss recent changes:

```sh
sudo -u relayirc sqlite3 /var/lib/relayirc/irc.db ".backup '/var/lib/relayirc/backup.db'"
```

The database also holds shared images, up to `--image-space`. It does not shrink when they are deleted, but the space
is used again.

Keep the key apart from the database, since the two together reveal stored messages.

## Upgrades

Back up, replace the binary or image, and restart. The database is upgraded at startup, and older versions
cannot open it afterwards.

## Releasing

Set `version` in `Cargo.toml`, run `cargo check` to update `Cargo.lock`, and merge. Then tag the commit:

```sh
git tag v0.1.0
git push origin v0.1.0
```

The release workflow builds archives for Linux (x86-64, ARM64) and macOS (ARM64), and drafts a release on
GitHub for you to check and publish. It also pushes the container image, which is public at once, before
the release is.
