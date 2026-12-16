# RelayIRC

A lightweight, RFC 1459 / IRCv3-compatible chat server and terminal client, written in Rust.

- **`relayirc-server`**: async TCP/TLS server. Works with irssi, WeeChat and other standard clients.
- **`relayirc-client`**: terminal client with channels, private messages, completion and unread markers.
- **`relayirc-proto`**: the parser, serializer and line codec they share, usable on its own.

## Quick start

```sh
cargo build --release

# Terminal 1
./target/release/relayirc-server

# Terminals 2 and 3
./target/release/relayirc-client --nick alice --channel '#lobby'
./target/release/relayirc-client --nick bob --channel '#lobby'
```

You need a recent stable Rust toolchain and a C compiler (for the TLS library).

## Server

By default the server listens on `127.0.0.1:6667`, reachable only from the same machine. To accept
outside connections, pass `--bind 0.0.0.0:6667`.

| Option | Default | Purpose |
|---|---|---|
| `--bind` | `127.0.0.1:6667` | Plaintext listen address |
| `--tls-cert`, `--tls-key` | none | PEM files; giving both enables TLS |
| `--tls-bind` | `127.0.0.1:6697` | TLS listen address |
| `--tls-only` | off | No plaintext listener |
| `--sts`, `--sts-port` | none | Days for which clients should insist on [TLS](docs/DEPLOYMENT.md#insisting-on-tls), and its port if clients see another than `--tls-bind` |
| `--ws-bind`, `--wss-bind` | none | WebSocket listen addresses, without and with TLS |
| `--ws-origin` | none | Site whose pages may connect by WebSocket; may be repeated |
| `--web-client` | off | Serve a web page to chat from, on the WebSocket addresses |
| `--ws-proxy` | none | Proxy that reports the actual client's address; may be repeated |
| `--metrics-bind` | none | Address to serve [metrics](docs/DEPLOYMENT.md#monitoring) on for Prometheus |
| `--server-name`, `--network` | `irc.relayirc.local`, `RelayIRC` | Names shown to clients |
| `--motd` | a greeting | Message text, or `@FILE` to read a file |
| `--password` | none | Required from every client; or set `RELAYIRC_PASSWORD` |
| `--db` | none | SQLite file for accounts, history, bans and registered channels; without it, these are off |
| `--operator` | none | Account that is a server operator; may be repeated |
| `--history` | `24h` | How long to keep messages: `1m` to `7d`, or `off` |
| `--history-key` | the `--db` file plus `.key` | Key that encrypts kept messages; created if missing |
| `--history-until-seen` | off | Delete kept messages once every member has them |
| `--web-url` | | Public address of the web client, for [sharing images](#sharing-images) from the terminal |
| `--images` | `24h` | How long to keep [shared images](#sharing-images): `1m` to `7d`, or `off` |
| `--image-size`, `--image-space` | 5, 1000 | Megabytes in one image, and in all of them |
| `--link-previews` | off | Show in the web client [what links are about](#link-previews) |
| `--max-clients` | 1024 | Simultaneous connections |
| `--rate`, `--burst` | 5, 10 | Messages per second, and burst, per client |
| `--ping-interval`, `--pong-timeout` | 60, 30 | Seconds |

Each option can also be set in the environment, such as `RELAYIRC_TLS_BIND` for `--tls-bind`. Set
`RUST_LOG=debug` for more logging. `SIGINT` and `SIGTERM` shut down cleanly, and `SIGHUP` reads a renewed
certificate without disconnecting anyone.

[docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) describes how to run it permanently, with systemd or Docker.

### Accounts

Start the server with `--db irc.db` to enable accounts. An account reserves its nickname: nobody else can
use it.

In the client, `/register <password>` creates an account for your current nickname. After that, start it
with `--account <name>` and it asks for the password. Other clients can use SASL PLAIN to log in, and
`/quote REGISTER * * <password>` to create an account.

Accounts are only offered over TLS, or to clients on the same machine, so that passwords cannot be
overheard. Keep a copy of the database file.

To change your password, enter `/passwd <current password>` and then `/passwd <new password>`. This
disconnects your other devices. If someone has forgotten theirs, reset it on the server, which can keep
running:

```sh
./target/release/relayirc-server --db irc.db set-password alice
```

A reset does not disconnect sessions that are already logged in.

### Several devices

Log in to the same account from up to ten devices, and they act as one user: others see one `alice` in the
member list, who leaves when the last device does.

- Messages you send or receive appear on all devices that are online.
- Joining or leaving a channel, or changing your nickname, applies to all of them.
- You are away once all devices are.
- A device that connects later gets the channels, and their recent messages if the server keeps any.

Each device has its own unread markers. Private messages sent while a device is offline reach it only if they
are [stored](#private-messages). This works with any client that logs in, and needs no settings.

### Message history

With `--db`, people who are logged in get the channel messages they missed when they come back, also after
a server restart. Messages are kept for 24 hours unless `--history` says otherwise; 7 days is the maximum.
With `--history-until-seen` they disappear sooner, as soon as everyone they are kept for has received them.

Channel operators can choose for their own channel. This applies to new messages:

| | |
|---|---|
| `/mode +H 12h` | Keep messages for 12 hours |
| `/mode -H` | Keep nothing |
| `/mode +D`, `/mode -D` | Delete messages once seen, or not |

The web client, and others that support `draft/chathistory`, can also load messages you have seen already.
Nobody can load messages from before they joined the channel.

These settings are remembered when the channel empties or the server restarts, until it has been unused for
30 days. Whoever joins an empty channel becomes its operator, though, and can change them, unless the
channel is [registered](#registered-channels).

Messages are kept for accounts that joined the channel and did not leave it with `/part`. Guests get no
history, and "everyone" does not include them. At most 500 messages per channel are kept. Deleting messages on the server does not remove them from the screens and logs of people
who received them.

Stored messages are encrypted: sender and text, but not channel names and times. The key is in
`irc.db.key`, next to the database, so back the two up separately, or use `--history-key` to keep the key
elsewhere. Whoever has both files can read the messages, and so can the running server. Without the key,
the server refuses to start; restore it, or start once with `--history off --images off`, which deletes all stored
messages.

#### Private messages

The server does not store private messages unless both people have asked for it, each for their own account:

| | |
|---|---|
| `/history on` | Store them for as long as the server's default |
| `/history 3d`, `/history 12h seen` | Store them for 3 days; for 12 hours, or until both have received them |
| `/history off` | Stop, and delete all of your conversations from the server at once |
| `/history` | Show the current choice |

If two people have chosen different times, the shorter one counts. You can then write to each other while
one of you is offline, and your other devices get what they have missed. `off` also deletes conversations
for the other person, though not from their screen. Other clients use `/quote HISTORY on`.

They are encrypted like messages in channels, so whoever runs the server **can** read them: it holds the key.
Who has a conversation with whom, and when, is not encrypted. At most 100 conversations per account are
kept.

### Private channels

A channel's operators can limit who gets in and who knows about it:

| | |
|---|---|
| `/mode +k <password>`, `/mode -k` | Require a password, as in `/join #den <password>`; or no longer |
| `/mode +l 20`, `/mode -l` | Allow at most 20 members; or any number |
| `/mode +i`, `/mode -i` | Let in only those who were invited with `/invite`; or anyone |
| `/mode +I bob`, `/mode -I bob` | Let `bob` in without an invitation, every time; or no longer |
| `/mode +s`, `/mode -s` | Hide the channel from everyone who is not in it; or show it |

Someone who is invited needs no password, but the limit still applies. Members can see the password, and so
can server operators. It is stored unencrypted if the channel is [registered](#registered-channels), so do not
use one that protects something else.

### Banning people from a channel

| | |
|---|---|
| `/mode +b *!*@192.0.2.*`, `/mode -b *!*@192.0.2.*` | Ban everyone with such an address; lift the ban |
| `/mode +e bob`, `/mode -e bob` | Make an exception for `bob`, whatever the bans say; or no longer |
| `/mode +b`, `/mode +e`, `/mode +I` | List the bans, the exceptions, and those who need no invitation |

Those who are banned can neither join nor speak. This does not remove them: use `/kick` for that. A name alone
is written in the lists as `bob!*@*`, and fits whoever uses that name. Only accounts keep their names from others.

### Replies, reactions and typing

Both clients can answer a particular message and react to it. On the web page, point at a message or tap it;
elsewhere, or without a mouse:

| | |
|---|---|
| `/reply <nick> <text>` | Answer the latest message of someone |
| `/devices`, `/devices remove <name>` | List your [devices that have keys](#keys-of-your-devices), or remove one |
| `/encrypt`, `/encrypt off` | [Encrypt](#encrypted-private-messages) what you write in this private conversation, or no longer |
| `/image <file>` | Share an [image](#sharing-images); Tab completes the file name |
| `/react <emoji> [nick]` | React to the latest message, or the latest of someone; again to take it back |
| `/typing off`, `/typing on` | Do not let others see that you are typing; or do |

While you write a message, people in the same conversation see that you are typing, but not what. Commands
are never announced. Replies and reactions are stored like messages where the server keeps history, and
count towards its 500 messages per channel. People with other clients see them if their client supports them;
otherwise a reply looks like any message, and reactions do not appear.

### Editing and deleting messages

The web page has buttons for both beside a message. The commands work in either client, in the conversation
you are looking at:

| | |
|---|---|
| `/edit <text>` | Give your latest message a new text |
| `/delete` | Delete your latest message |
| `/delete <nick>` | Delete the latest message of someone else, as an operator of the channel |

Everyone sees that a message was edited or deleted, and who deleted it if that was not its author. Both change
the server's copy as well, and reach people who were away if the channel or conversation has history. Deleting
is no guarantee: those who have read a message have read it, and other clients may go on showing it. Those that
do not know about editing show the new text as another message.

You can change a message for a day, or for as long as the server stores it if you are logged in. Without
stored messages, a restart of the server ends that.

### Formatting and spoilers

| Type | To get |
|---|---|
| `**text**`, `*text*` | **Bold**, *italic*; Ctrl+B and Ctrl+I on the web page |
| `~~text~~` | ~~Struck out~~ |
| `` `text` `` | `As it is`, for code |
| `\|\|text\|\|` | A spoiler: hidden until the reader asks for it |
| `/color <colour> <text>` | A message in a colour, such as `red`; a wrong name lists them all |

Marks count only around whole words, so `2*3*4` stays as it is. Write `\*` for a star that should never count.
Other IRC clients see the formatting too, and most show a spoiler as a block of colour that can be selected.

On the web page, click a spoiler to read it; in the terminal client, `/reveal` shows those of a conversation.
They stay covered in quotes, search results and notifications. Anyone can read them who wants to: do not use
them for secrets.

A line marks where new messages begin, if some came while you were not looking.

### Alerts, muting, and who comes and goes

Messages that name you, answer you or are private alert you: they are marked, and cause a notification or a
bell if you turned that on.

| Command | Effect |
|---|---|
| `/alert <word>`, `/unalert <word>` | Be alerted to a word or phrase too, or no longer. Case does not matter, and only whole words count. `/alert` lists them |
| `/mute`, `/unmute` | Not be alerted to anything in this conversation, or again. Takes a name for another one. The bell button on the web page does the same |

A muted conversation still counts its unread messages, but quietly, even if they name you. Both lists are kept
by the browser, not the server; for the terminal client, use `--alert <word>` and `--mute <name>`.

Three or more lines in a row about people joining, leaving or changing names become one, such as "carol and
dave joined; bob left". Click it to see each of them; in the terminal client, `/fold` does so for the conversation.

### Several lines

A message can have up to 24 lines. Press Shift+Enter for a new one on the web page, or Alt+Enter or Ctrl+J in the
terminal client, which shows it as `↵` while you type. Pasted text keeps its lines and is never sent by itself.

It is a single message, so it can be answered, edited and deleted as a whole. People with other IRC clients may
get each line as a message of its own; of those, only the first disappears if you delete it.

### Searching

`/search <words>` finds messages in the conversation you are looking at that contain all of the words, also as
parts of longer ones. Add `from:nick` for those of one person. In the server's own window, or with "Everywhere"
on the web page, it looks in all conversations. The web page also has a button for it, and takes you to a
message when you choose it.

It looks at what your client has loaded and, if you are logged in, at what the server keeps for you: nothing
from before you joined a channel, and nothing older than the [history](#message-history). Without an account,
only the first.

### Registered channels

Normally a channel belongs to whoever joins it first, and is forgotten when it empties. To keep one, log
in, join it, and as its operator use `/mode +r`:

| | |
|---|---|
| `/mode +r`, `/mode -r` | Register the channel to your account; release it |
| `/mode +a bob`, `/mode -a bob` | Make the account `bob` a permanent operator, or not |
| `/mode +a` | List the owner and the permanent operators |

The owner and permanent operators get operator status whenever they join, even if the channel is
invite-only or they are banned. Nobody else gets it for being first. The topic, modes, bans and exceptions are kept
while the channel is empty and across restarts. An account can own 20 channels. A channel that nobody has
used for 90 days is released.

### Server operators

Server operators look after the whole server. Register an account first, then restart with its name:

```sh
./target/release/relayirc-server --db irc.db --operator alice
```

Logging in to that account is enough to become an operator, so give it a good password.

| | |
|---|---|
| `/kill <nick> [reason]` | Disconnect someone |
| `/kline [time] <nick or address> [reason]` | Ban an address, or a range such as `192.0.2.0/24`, and disconnect everyone there. The time is like `30m`, `12h` or `7d`; without one, the ban is permanent |
| `/kline` | List bans |
| `/unkline <address>` | Lift a ban |

They can also join any channel and use `/kick`, `/mode`, `/topic` and `/invite` in channels they are not
in, for example `/mode #lobby -r` to release a channel. All of this is written to the server's log. Other
members see it too, and `/whois` shows who is a server operator. `/mode <your nick> -o` gives the status up
until the next login.

Bans go by address, so people who share one are banned together, and a banned person can return from
another address. A ban that would include a connected server operator is refused.

### Web client

The server can offer a web page to chat from:

```sh
./target/release/relayirc-server --ws-bind 127.0.0.1:8067 --web-client
```

Open <http://localhost:8067>, also in a second window to talk to yourself. For others to use it, serve it
with TLS, or they cannot log in to accounts:

```sh
./target/release/relayirc-server --tls-cert cert.pem --tls-key key.pem \
  --wss-bind 0.0.0.0:8443 --web-client
```

The page works on phones, reconnects by itself, and has most commands of the terminal client; `/help`
lists them. It remembers the nickname and channels, never passwords. If you are logged in, it loads the
latest messages that the server [keeps](#message-history), and older ones as you scroll up.

Notifications for mentions, replies to you and private messages are off until you turn them on with the
button in the sidebar. They need `https://` or `localhost`, and an open page. Some phones do not allow them.

### Sharing images

With `--web-client` and `--db`, people who are logged in can share images from the web page: press 📷, paste a
picture, or drop files on the conversation. PNG, JPEG, GIF, WebP and whatever else the browser can open will do.
Everyone on the page sees the image below its link. In other clients, the link opens it in a browser.

In the terminal client, `/image ~/photo.jpg` does the same for PNG, JPEG, GIF and WebP files. Many terminals fill in
the path when you drop a file on them. The server has to say where its web client is:

```sh
./target/release/relayirc-server ... --web-client --web-url https://chat.example.org/
```

- **Anyone with the link can see an image**, without logging in. Links cannot be guessed.
- The server deletes images after 24 hours, or the time given with `--images`. Deleting your message deletes
  its image as well, though browsers that have shown it may keep a copy for five minutes. In a channel with
  `+D`, images stay for the full time.
- Before a photo is sent, the client removes what it tells about where and with what it was taken. GIFs are sent
  as they are. The web page also makes large photos smaller, while the terminal client refuses them.
- Images are stored in the database, encrypted with the same key as messages. An account can fill a tenth of
  `--image-space`.
- The page only shows images from its own server. Others stay links, as loading them would tell their servers
  who is reading.

### Link previews

With `--link-previews` and `--db`, the web page shows the title and description of linked pages to people who are
logged in. This is off by default, as the server opens the links for it:

- The sites see the server's address, and that someone has looked at the link, but not who.
- Anyone who can post a link can make the server open it. It only connects to public addresses, at the usual
  ports 80 and 443, so nothing on its own machine or in its network can be reached through it. A site that is
  public but trusts the server's address could be.
- It only does so for channels. Links in private messages are often personal, and some work only once.

Pictures are not shown. If the server cannot read a page within 8 seconds, the link stays as it is. What it finds
is kept in memory for an hour, for up to 1000 pages.

### WebSocket

Other web pages can connect by WebSocket, following the [IRCv3 specification](https://ircv3.net/specs/extensions/websocket).

```sh
./target/release/relayirc-server --tls-cert cert.pem --tls-key key.pem \
  --wss-bind 0.0.0.0:8443 --ws-origin https://chat.example.org
```

Browsers are refused unless the page's site is listed with `--ws-origin`. Otherwise any website could use
its visitors' browsers to reach the server, even on a private network. `--ws-origin '*'` allows all sites.

To run behind a web server such as nginx, see [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md#websocket-behind-nginx).

### TLS with a self-signed certificate

```sh
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 365 \
  -subj /CN=localhost -addext subjectAltName=DNS:localhost \
  -addext basicConstraints=critical,CA:FALSE -keyout key.pem -out cert.pem

./target/release/relayirc-server --tls-cert cert.pem --tls-key key.pem
./target/release/relayirc-client --server localhost --tls --tls-ca cert.pem --nick alice
```

`CA:FALSE` matters: the client rejects a CA certificate presented as a server certificate. Without
`--tls-ca`, the client trusts the public certificate authorities.

## Client

| Command | |
|---|---|
| `/join <#channel> [password]`, `/part [#channel] [reason]` | Join; leave, or close a private conversation |
| `/msg <target> [text]`, `/me <action>` | Private message; action |
| `/nick <nick>`, `/whois <nick>` | Rename yourself; look someone up |
| `/ignore [nick]`, `/unignore <nick>` | Hide what someone writes, or list who is ignored; show it again. Start with `--ignore <nick>` to do so from the beginning |
| `/monitor [nick]`, `/unmonitor <nick>` | Be told when someone comes and goes, or list them; no longer. Start with `--monitor <nick>` to do so from the beginning |
| `/setname <name>` | Change your real name, which `/whois` shows |
| `/away [reason]` | Mark yourself as away, or without a reason as back |
| `/topic [#channel] [text]` | Show or change the topic |
| `/kick [#channel] <nick> [reason]`, `/invite <nick> [#channel]` | Remove; invite |
| `/mode [target] [modes] [params]` | Show or change modes, as in `/mode +o bob` |
| `/kill`, `/kline`, `/unkline` | For [server operators](#server-operators) |
| `/list`, `/names [#channel]` | List channels; refresh members |
| `/register <password>`, `/passwd <password>` | Create an account for your nickname; change its password, entering the current one first |
| `/connect <address> [password]`, `/disconnect [reason]` | Open [another server](#several-servers); leave this one |
| `/reconnect` | Connect again now, without waiting for the next attempt |
| `/bell on`, `/bell off` | Ring the terminal's bell for mentions, replies to you and private messages, or not. Start with `--bell` to turn it on |
| `/quit [reason]`, `/help` | Leave all servers and exit; show commands |

Where the channel is optional, it defaults to the one on screen. `//text` sends a line starting with `/`.

If the connection drops, the client reconnects by itself, waiting from 2 seconds up to 2 minutes between
attempts. It returns to your channels and takes your nickname back when the server releases it. If you
are logged in, you also get the channel messages you missed. It stops trying if the server rejects the server
password, if you change your password on another device, or if a server operator disconnects you.

Members who are away are dimmed in the member list.

### Several servers

Add servers with `--also`, or while the client runs with `/connect`:

```sh
./target/release/relayirc-client --server irc.example.org --tls --nick alice --channel lobby \
  --also ircs://irc.example.net/rust,help \
  --also 'ircs://alice2@chat.example.com:7000/den?login'
```

An address has the form `ircs://nick@host:port/channel,channel`, of which only the host is needed. `irc://`
connects without TLS. Put `?ca=cert.pem` at the end to trust only the certificates in that file, as `--tls-ca`
does for the first server.

To log in to the account with that nickname, add `?login` after `--also`, and you are asked for the password. With
`/connect`, enter the password after the address; it is hidden as you type. The passwords for the first server
are never sent to another one.

The sidebar lists the conversations of each server below it. Commands apply to the server on screen, except
for `/alert`, `/bell`, `/typing` and `/quit`, which apply to all. What you are typing stays with its server. If a
server cannot be reached, the client keeps trying, without disturbing the others.

The [web client](#web-client) only connects to the server it comes from.

| Key | |
|---|---|
| `Tab` | Complete nicknames, channels and commands; press again to cycle |
| `Up`, `Down` | Input history |
| `Ctrl+N`, `Ctrl+P` | Next and previous conversation, also across servers |
| `PgUp`, `PgDn` | Scroll |
| `Ctrl+A`, `Ctrl+E`, `Ctrl+W`, `Ctrl+U` | Start, end, delete word, delete to start |
| `Ctrl+C` | Quit |

## Wire protocol

Any TCP tool will do, for example `nc -C 127.0.0.1 6667`. `C:` and `S:` mark the two sides.

```text
C: NICK alice
C: USER alice 0 * :Alice
S: :irc.relayirc.local 001 alice :Welcome to the RelayIRC Network, alice!~alice@127.0.0.1
   ... 002-005, then 375, 372 and 376 ...
C: JOIN #lobby
S: :alice!~alice@127.0.0.1 JOIN #lobby
S: :irc.relayirc.local 353 alice = #lobby :@alice
S: :irc.relayirc.local 366 alice #lobby :End of /NAMES list
S: :bob!~bob@127.0.0.1 JOIN #lobby
S: :bob!~bob@127.0.0.1 PRIVMSG #lobby :hi alice
```

[docs/PROTOCOL.md](docs/PROTOCOL.md) lists every command, reply and limit.

## Architecture

```text
 socket -> read loop --+                        +-> SendQ (256) -> write loop -> socket
 socket -> read loop --+-> event queue -> hub --+-> SendQ (256) -> write loop -> socket
 socket -> read loop --+      (1024)            +-> SendQ (256) -> write loop -> socket
```

One task, the hub, owns all state and handles one event at a time, so there are no locks. It never
waits for a client: whoever cannot keep up is disconnected. See
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Benchmarks

`cargo run --release -p relayirc-server --example bench -- [members] [messages]`

Measured on a laptop (AMD Ryzen 5 7535HS, Linux) over loopback. Server and clients share the CPU, and
the rate limit is off.

| | |
|---|---|
| Parse a `PRIVMSG`, borrowed / owned | 84 ns / 174 ns |
| Serialize a `PRIVMSG` | 126 ns |
| 100-member channel, 10,000 messages | 4.3 M deliveries/s; latency p50 0.5 ms, p99 1.0 ms |
| 500-member channel, 5,000 messages | 4.3 M deliveries/s; latency p50 3.0 ms, p99 7.6 ms |

Latency is measured under full load from one sender. Expect different numbers over a real network.

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
```

The web client has tests of its own. The second set opens it in real browsers:

```sh
node --test crates/relayirc-server/tests/web/irc.test.mjs

cargo build -p relayirc-server
cd crates/relayirc-server/tests/browser
npm ci && npx playwright install chromium firefox webkit
npm test
```

Clippy is configured to reject `unwrap`, `expect`, `panic!` and `todo!` outside tests, and `unsafe`
is forbidden.

## Encrypted private messages

In the terminal client, open a private conversation and enter `/encrypt`. From then on, the server passes on what
you both write there without being able to read it. Both of you need an account and RelayIRC's terminal client.

> **Not finished.** You cannot check yet whether the keys you get really belong to the other person. So this keeps
> messages from someone who reads the server's traffic or database, but **not from a server that actively
> cheats**. Nobody independent has reviewed it either. Do not rely on it where much is at stake.

- Encryption is off until one of you turns it on. It then also turns on for the other person, who could
  otherwise give away in an answer what you wrote.
- It stays on after a restart. If a message cannot be encrypted, it is not sent, and you get its text back.
  `/encrypt off` turns it off again on your device.
- You are told if someone has a new device that can read along, and if a message arrives that was not encrypted.
- The other person has to be online: the server does not store these messages. `/search` finds them only in what
  the client still shows, and they cannot be changed, only deleted.
- The web client and other IRC clients show a notice in place of the message.

The server still sees who writes to whom and when, roughly how much, reactions, and that someone is typing. It can
also see [images](#sharing-images) that you share, as only the link is encrypted. Channels are not encrypted.

### Keys of your devices

When you log in with the terminal client, it creates keys for this device and tells the server the public ones. The
secret ones stay in `~/.local/share/relayirc`, or the directory given with `--data-dir`, in a file that only you can
read. The file is not protected by a password, so whoever can read it has the keys. Do not copy it to another
device: each makes its own. Only one client at a time can use it.

`/devices` lists your devices that have keys. If you lose one, remove it with `/devices remove` and change your
password, as it could log in and return otherwise.

## Not included

Server-to-server links, and end-to-end encryption of channels.

## License

MIT
