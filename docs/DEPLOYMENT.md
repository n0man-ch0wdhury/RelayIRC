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
    # Longer than --ping-interval, after which the server sends something.
    proxy_read_timeout 120s;
}
```

Clients then connect to `wss://chat.example.org/irc`.

To offer the web client as well, add `RELAYIRC_WEB_CLIENT=true`, and use `location /` in place of
`location /irc`. For a page under a path, end both with a slash: `location /irc/` with
`proxy_pass http://127.0.0.1:8067/;`. `RELAYIRC_WS_ORIGIN` is required here even for the server's own page.

`RELAYIRC_WS_PROXY` matters. Without it, all these users would share the proxy's address, so a ban would
hit everyone. The server then logs a warning and offers no accounts to them. Name only proxies that you
control, because the server believes whatever addresses they report.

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
GitHub for you to check and publish. It also pushes the container image, which is public at once if the
package is. GitHub creates the package as private the first time; change that in its settings.
