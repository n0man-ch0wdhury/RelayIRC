# Architecture

## Crates

| Crate | Contents |
|---|---|
| `relayirc-proto` | `message` (parse and serialize), `codec` (framing and size limits), `names` (validation and case folding), `numerics` |
| `relayirc-server` | `server` (listeners, lifecycle), `session` (one connection), `hub` (all state), `channel` (channel rules), `accounts` (storage and passwords), `history` (missed messages), `database` (the SQLite file), `vault` (encryption), `registry` (server bans and registered channels), `images` (shared images), `previews` (linked pages), `keys` (public keys of devices), `network` (address ranges), `websocket` (translation to lines, proxies), `web` (the web client's files), `metrics`, `rate_limit`, `tls` |
| `relayirc-client` | `net` (connection tasks), `link` (reconnection), `app` (state of one server, no I/O), `servers` (several of them), `upload` and `picture` (sharing images), `keys` (the secret keys of this device), `ui` (drawing, no state changes) |

The server is a library with a thin `main.rs`, so tests and benchmarks run it in-process.

## The hub

`Hub` is a single task that owns every client, nickname and channel. Sessions send it events through
one bounded queue, and it applies them one at a time. Consequences:

- There are no locks, and no command sees another half-applied. Two clients asking for the same
  nickname are simply ordered.
- All clients see channel events in the same order.
- Authorization cannot race with a change of status. `KICK`, `MODE` and `+t`-protected `TOPIC` go
  through one check, `Hub::require_operator`, in `hub.rs`.
- State is limited to one core. A message costs one serialization plus one queue push per recipient.
  Sharding by channel would be the next step, if that ever became the bottleneck.

A `User` is what others see: a nickname, an account, channels. A `Client` is one connection. Every client
has a user, and an account's devices share one. The IDs have distinct types, so that a connection cannot be
mistaken for a person. There is at most one registered user per account, kept in an index.

Handlers are grouped under `hub/`: `registration`, `accounts`, `devices`, `channels`, `history`, `messaging`, `changes` (editing and deleting), `search`, `operators`, `ownership`,
`presence`, `private` and `queries`.

## Backpressure

| Queue | Size | When full |
|---|---|---|
| Sessions to hub | 1024 events | Sessions wait and stop reading, so TCP slows the senders |
| Hub to each client (SendQ) | 256 entries | The client is disconnected: `Max SendQ exceeded` |

The hub only ever uses `try_send`. It cannot block on a client, so the two queues cannot deadlock.

Details that matter:

- **One reply, one entry.** The lines answering a command are queued together. Otherwise `LIST` on a
  server with 300 channels would disconnect a healthy client.
- **Shared broadcasts.** A message is serialized once per tag combination in use (four at most) and
  the bytes are reference-counted across recipients.
- **Overflow is handled after the event.** Clients that overflow are marked, then removed once the
  broadcast is complete. Announcing a removal can overflow others, so this repeats until none are left.

The SendQ is limited by entries, not bytes. Most entries are one line of up to about 4 KiB, but a
`LIST` reply grows with the number of channels. Size `--max-clients` with that in mind.

## Connection life cycle

```text
 accepted -> [TLS handshake] -> unregistered -> registered -> closing -> closed
                                     |              |            ^
                                     +--------------+------------+
```

**Registration** needs `NICK`, `USER`, and the end of `CAP` negotiation if it was started, in any
order. The password is checked at that moment. Clients that have not registered within 60 seconds
are dropped, which also frees any nickname they were holding.

**Closing** always goes through the hub, whatever the cause:

1. On EOF, a read or write error, or a ping timeout, the session sends `Disconnect`. For `QUIT`, SendQ
   overflow, a registration timeout or shutdown, the hub acts on its own.
2. The hub removes the client, sends `QUIT` to everyone sharing a channel, and sets the close signal.
3. The write loop sends what is queued, then `ERROR :<reason>`, within 5 seconds. For a slow consumer
   it skips the queue, and finishes only the line it was in the middle of.
4. The session reads and discards input for up to half a second. Closing a socket with unread input
   makes the kernel send a reset, which could destroy the `ERROR` line.

Writes are cancel-safe, so a blocked socket never delays the close signal.

**Shutdown** (`SIGINT` or `SIGTERM`) stops the listeners, sends every client a `NOTICE` and an `ERROR`,
and waits for the sockets to flush, up to a limit.

## WebSocket

A session only knows byte streams. For a WebSocket, `websocket` runs the session on one end of an in-memory
pipe and translates at the other, one message per line. The pipe holds 16 KiB each way, so backpressure
works as with a socket: a client that stops reading fills the pipe, then its SendQ, and is dropped.

The address behind a proxy is taken from `X-Forwarded-For`, read from the end and only past proxies named
in the configuration, since a client can put anything at the beginning.

### Web client

`web/` holds a few static files that are compiled into the server. There is no build step and nothing is
loaded from elsewhere. `irc.js` has the protocol and state without touching the page, so it is tested
outside a browser; `app.js` draws it. `format.js` reads and writes formatting codes, as `format.rs` does in
the terminal client. `summary` in `irc.js` and `presence.rs` are such a pair too, with the same test cases.

Messages come from strangers, so they are only ever inserted as text. As a second barrier, the
`Content-Security-Policy` allows only the page's own scripts and connections.

The server's own page may connect without `--ws-origin`, if `Origin` and `Host` agree. This is limited to
TLS, `localhost` and bare addresses: over plain HTTP, anyone could point a domain of theirs at the server,
and its pages would pass.

### Images

Uploads go over HTTP, as they would hold up a chat connection. They need a permit from the hub, which knows who
is logged in. So there is no password to check, and no cookie that another website could make use of.

Images never pass through the hub. `Images` has its own database connection, used on blocking threads, and the hub
only asks it for permits and deletions. At most 32 are sent or received at once, which bounds the memory they
take. The type is taken from the content and never from the uploader, SVG is refused as it can contain
scripts, and images are served with a policy that forbids everything.

The terminal client uploads in a task of its own, so that a slow upload does not hold up the chat. It believes the
server's web address only if that is `https` and not on the user's machine, unless the server is there too.
`picture` copies from a file only the parts known to matter for how the image looks, and leaves out everything else.
So it needs no decoder, and unknown kinds of metadata are left out too.

The hub remembers which images a message refers to for as long as it can be deleted. Only the uploader's own are
deleted with it: otherwise anyone could quote a link, delete their message, and so delete the image.

### Link previews

Here strangers choose where the server connects to, which must not become a way into its network. `Fetcher`
looks a name up once, refuses it if any of the addresses is not public, and connects to those same addresses: a
second lookup could be answered differently. Each redirect goes through the same checks. IPv6 ranges that
embed IPv4 addresses are refused as a whole.

A page is read up to the end of its head, 1 MB at most, and everything together may take 8 seconds. The small
parser only looks for titles and descriptions, and never fails on garbage. The result is text, and shown as such.

The hub remembers answers, and lets everyone who asks about the same page wait for a single request. The web
client asks for one link at a time, and only when it is in view.

### Encrypted messages

The cryptography is that of [vodozemac](https://github.com/matrix-org/vodozemac), as used by Matrix. `keys` in the
client wraps it and keeps its state in a file, and `app/encryption` decides what is sent and shown.

- The state is saved before anything encrypted with it is sent, because a key used for two messages would reveal
  something about both. A lock keeps a second client from using the same state.
- `must_encrypt` guards all ways to send text to a person. It is true from the moment that the user asks for
  encryption, while the keys are still on their way, and when the keys cannot be used at all.
- A conversation is with an account, not with a nickname, so it does not follow when someone changes theirs.
- The server compares the devices addressed with those it knows. Otherwise a new device would miss messages without
  anyone noticing. Clients announce new devices, as a dishonest server could add one to read along.

## Metrics

Counters are atomics that any task may raise; the hub updates the gauges after each event. A request only
reads them, so it neither waits for the hub nor delays it, and works when the hub is overloaded or the
server full. Labels come from fixed lists, never from users, so their number is bounded.

## Watchdog and rate limit

Both live in the session's read loop.

After 60 seconds without a line from the client, the server sends `PING`. If another 30 seconds pass
in silence, it disconnects the client. Any line counts as a sign of life, not only `PONG`.

The token bucket allows 10 messages at once and 5 per second after that. A client over the limit is
*delayed*, not cut off: the session stops reading until a token is available. Nothing is lost, and
pasting a few lines is not punished.

## Accounts

Accounts are stored in SQLite, with passwords hashed by Argon2id. The file is readable only by its owner.

Hashing takes tens of milliseconds by design, and the disk can be slow, so neither may happen in the hub.
A worker thread owns the database. The hub hands it a job through a bounded queue and gets the result back
as an ordinary event; if the queue is full, the login is refused. A client has at most one job at a time,
and its registration waits for the result, even if it has already sent `CAP END`.

The hub keeps the names of all accounts in memory, because it checks them on every `NICK`. A connecting
client usually sends `NICK` before it logs in, so a reserved nickname is refused only at the end of
registration.

Guessing is limited per connection and, because reconnecting is cheap, also per address. The count per
address rises when an attempt starts rather than when it fails, so parallel connections gain nothing. Its
downside is that people behind one address share the limit.

A client that logs in to an account in use joins the user who is there. Until it has registered it has a
user of its own, which is then dropped. This also covers a connection that died unnoticed: the new one works
at once, and the old one times out without anyone seeing it.

## History

The hub keeps history in memory and answers from there. A round trip to the database would let live
messages overtake replayed ones. Every change also goes through a bounded queue to a thread that writes it
to SQLite in batches. If the disk falls behind, the hub drops the write rather than wait, which only
matters after a restart.

For each channel there is a list of messages and, for each account, the IDs of the last one received and of
the point where it joined, before which it gets nothing. IDs are the time in microseconds, adjusted to be unique, so they also order and date the messages.

Being queued for a client does not mean a message arrived, and neither does hearing from the client
afterwards, as it may have spoken before the message reached it. The hub therefore queues a `PING` with an
ID behind the messages. Clients answer in order, so the matching `PONG` proves that everything before it
arrived, and only then does the position advance. When in doubt, messages are repeated rather than lost,
and the client drops duplicates by ID.

A client with `draft/chathistory` fetches messages itself, perhaps only some. The hub remembers which of the
missed ones it has not fetched, and does not advance the position until there are none.

A private conversation is stored like a channel with two readers. Its key is both accounts' names with a
space between, which no channel or account can contain, and a client only ever names the other half, so it
cannot ask for a conversation that it is not part of. The check that both accounts want this is made for
each message. When one turns it off, its conversations are deleted as a whole: half of one would still tell
what it was about.

The writer thread encrypts each message with AES-256-GCM, bound to its ID and channel. This protects copies
of the database, not a machine that holds the key as well. Channel names, times and the list of readers,
and with them who has private conversations, stay readable, as queries need them. A power failure can lose the last moments of writes.

The settings made with `+H` and `+D` are stored too, because falling back to a default could start keeping
messages in a channel that had turned it off. For the same reason, a full table refuses new entries instead
of dropping old ones.

A sweep every few seconds deletes messages that have expired, and under `+D` those that every account has
received. `secure_delete` makes SQLite overwrite them in the database file.

## Moderation

Two checks guard every privileged action: `require_operator` for channels and `require_server_operator`
for the server. The first also accepts the owner of a registered channel, its permanent operators and
server operators, and logs when one of the last steps in.

Server operators are named on the command line, not in the database, so that nobody can gain the status
through the server itself. The accounts must exist at startup. Otherwise whoever registered the name first
would get the status.

The registry holds server bans and registered channels in memory and writes them like history does. A
registered channel does not exist in the hub while it is empty. The first join restores it before checking
bans and invitations, and drops it again if the join is refused.

## Client reconnection

`Link` holds either the connection or the progress towards the next one, and the event loop waits on it
alongside the keyboard. The interface therefore stays usable while offline.

- The delay doubles from 2 seconds to 2 minutes, less up to a quarter at random, so that clients cut off
  by a server restart do not all return at once. It starts over after a connection that lasted 30 seconds.
- `App` keeps the list of channels the user wants to be in. Joining adds to it; parting, being kicked or
  closing the buffer removes. A second drop in the middle of rejoining therefore loses nothing.
- When logged in, the client waits for the end of the message of the day before rejoining. If the server has
  put it into channels by then, other devices are online, and what is missing was left there on purpose.
  Rejoining it would bring it back for all devices.
- After a network failure the server may still hold a guest's old session, and with it the nickname. The client
  registers under a fallback name and asks for the old one when it sees that session quit.
- A failed *first* connection ends the program, since it usually means a mistyped address. Further servers
  are retried instead, as the others can be used meanwhile.

With several servers, there is an `App` and a `Link` for each. `App` knows nothing of the others: what concerns
them, such as `/quit`, it leaves as a `Request` for `Servers`. The event loop waits on all links, and starts
with a different one each time, so that a busy server does not hold up the rest. Only the first server gets the
passwords from the command line; `Servers` does not even keep them.

## Untrusted input

- The codec holds at most one maximum-size line per client. Longer lines are skipped as they arrive
  and answered with `417`. A line that reaches 64 KiB without ending closes the connection.
- The serializer returns an error for anything that would parse differently on the other side, such
  as embedded line breaks. A message can never smuggle in a second command.
- Ban masks are matched in O(mask × text), with no exponential case.
- The client strips control characters and bidirectional overrides from everything it displays, so a
  message cannot carry terminal escape sequences.

## Tests

`crates/relayirc-server/tests/integration.rs` runs a real server on an ephemeral port. To show that
something was *not* sent, tests use `PING` as a fence: the hub handles events in order, so whatever
preceded the `PONG` is everything there was. That avoids sleeps and the flakiness they bring.
