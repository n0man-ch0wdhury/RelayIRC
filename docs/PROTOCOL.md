# Protocol

```text
[@tags] [:prefix] <COMMAND> [params...] [:trailing]\r\n
```

A bare `\n` is also accepted. Text must be UTF-8 (`UTF8ONLY`); other messages are ignored with a
`NOTICE` to the sender.

## WebSocket

Each message carries one line, without the line ending. The server supports the subprotocols
`text.ircv3.net` and `binary.ircv3.net`, and uses text if the client names neither. Any path is accepted. A
browser whose `Origin` is not allowed gets HTTP status 403. Messages over 8192 bytes end the connection.
With `--web-client`, requests that do not ask for a WebSocket are answered with the web client's files.
Otherwise everything below applies unchanged.

## Limits

| | |
|---|---|
| Line, without `message-tags` | 512 bytes, including CRLF |
| Line, with `message-tags` | 4096 bytes in total, of which 512 for everything after the tags |
| Nickname / username / channel name | 30 / 10 / 50 bytes |
| Topic / kick reason / away reason | 300 / 200 / 200 bytes, then truncated |
| Channels per client | 50 |
| Bans per channel | 100 |
| Targets per message | 4 |
| Mode parameters per command | 3 |

The 512-byte limit still applies after the tags because the message may be relayed to clients without
the capability. Relayed lines gain a prefix and are truncated to 512 bytes if necessary, never in the
middle of a character; messages are [divided](#several-lines) instead.

Names are compared under `CASEMAPPING=rfc1459`: case-insensitively, with `{}|^` as the lowercase forms
of `[]\~`.

## Capabilities

`CAP LS`, `LIST`, `REQ` and `END` are supported. `REQ` is all or nothing.

| Capability | Effect |
|---|---|
| `message-tags` | Raises the line limit, relays client-only (`+`) tags, adds `msgid`, enables `TAGMSG` |
| `server-time` | Adds a `time` tag to messages from users |
| `echo-message` | Returns the client's own messages to it |
| `multi-prefix` | Shows `@+` rather than only `@` in `NAMES` and `WHO` |
| `batch` | Groups replayed messages |
| `away-notify` | Sends `AWAY` when someone in a shared channel leaves or returns, and when someone joins while away |
| `account-notify` | Sends `ACCOUNT <account>` when someone in a shared channel logs in |
| `account-tag` | Adds an `account` tag to messages from users who are logged in, except replayed ones |
| `extended-join` | `JOIN` includes the account, or `*`, and the real name |
| `sasl` | Login with `AUTHENTICATE`; only `PLAIN`. Requires accounts |
| `setname` | Sends `SETNAME` when someone in a shared channel, or oneself, changes their real name |
| `invite-notify` | Sends `INVITE` when someone is invited to a channel one is in |
| `userhost-in-names` | `NAMES` shows `nick!user@host` |
| `no-implicit-names` | Leaves out the member list after `JOIN` |
| `extended-monitor` | Sends `AWAY`, `ACCOUNT` and `SETNAME`, if enabled, also for those on one's `MONITOR` list |
| `labeled-response` | Answers a command with a `label` tag in one message or batch with the same label, or `ACK`. Requires `batch` |
| `draft/message-redaction` | The server accepts `REDACT`, and sends it when a message is [deleted](#editing-and-deleting) |
| `relayirc/edit` | None on live messages: tells that the server checks [`+draft/edit`](#editing-and-deleting). Stored changes are included in history. Requires `message-tags` |
| `soju.im/search` | The server accepts [`SEARCH`](#searching). Requires history |
| `draft/multiline` | Messages can have [several lines](#several-lines). Requires `batch` and `message-tags` |
| `standard-replies` | None: the server uses `FAIL` and `NOTE` only for commands that define them |
| `cap-notify` | None, as capabilities never change. On after `CAP LS 302` |
| `sts` | Not to be requested. Shown after `CAP LS 302` if the server runs with `--sts` |
| `draft/account-registration` | The server accepts `REGISTER`. Requires accounts |
| `draft/event-playback` | Stored reactions are included in history. Requires history and `message-tags` |
| `draft/chathistory` | The server accepts `CHATHISTORY`, and does not send missed messages by itself. Requires history |

`sasl`, `draft/account-registration`, `draft/chathistory` and `draft/event-playback` are offered only if the server has a database and the client uses TLS or a loopback address.

## Commands

| Command | Notes |
|---|---|
| `PASS <password>` | Before registration, if the server has a password |
| `NICK <nick>` | |
| `USER <user> <mode> <unused> <realname>` | Shown as `~user`, since it is not verified |
| `AUTHENTICATE <mechanism or data>` | Before or after registration |
| `REGISTER <account> <email> <password>` | The account is `*` or the current nickname; the email is ignored |
| `HISTORY [<time>\|ON\|OFF] [SEEN]` | Whether to store private messages, see [below](#private-messages). Specific to RelayIRC |
| `PASSWD <password>` | Changes the password of the account one is logged in to. Sent twice, see below. Specific to RelayIRC |
| `PING <token>`, `PONG` | |
| `QUIT [reason]` | |
| `JOIN <#a[,#b]> [password[,password]]` | `JOIN 0` leaves every channel. The creator becomes operator |
| `PART <#a[,#b]> [reason]` | |
| `TOPIC <#channel> [text]` | Empty text clears the topic |
| `KICK <#channel> <nick[,nick]> [reason]` | Operators |
| `INVITE <nick> <#channel>` | Members; operators if `+i` |
| `MODE <#channel> [modes] [params]` | Operators, except to view; some modes only for the owner |
| `MODE <nick> [modes]` | Only for oneself; `i` hides from `WHO`, `-o` gives up server operator status |
| `PRIVMSG <target[,target]> <text>` | |
| `NOTICE <target[,target]> <text>` | Never answered with an error |
| `BATCH +<name> draft/multiline <target>`, `BATCH -<name>` | A message of [several lines](#several-lines) |
| `REDACT <target> <msgid> [reason]` | [Deletes a message](#editing-and-deleting). The reason has up to 200 bytes |
| `ENCRYPTED <action> ...` | Sends a [message that the server cannot read](#encrypted-messages) |
| `KEYS <action> ...` | Publishes and gets [keys of devices](#keys) |
| `PREVIEW <reference> <url>` | Asks what a [linked page](#link-previews) is about |
| `UPLOAD` | Asks to upload an [image](#images) |
| `SEARCH <attributes>` | [Finds messages](#searching) in the history |
| `TAGMSG <target>` | For [reactions and typing](#replies-reactions-and-typing). Never answered with an error |
| `LIST [#a[,#b]]`, `NAMES <#a[,#b]>` | |
| `SETNAME <realname>` | Up to 100 bytes |
| `MONITOR + <nick[,nick]>`, `- <nick[,nick]>`, `C`, `L`, `S` | Add, remove, clear, list, or show who is online. Up to 100 nicknames per connection |
| `AWAY [reason]` | Without a reason, no longer away. Counts once all [devices](#several-devices) are away |
| `WHO [#channel or mask] [%fields[,token]]` | With fields, answers `354` as in WHOX |
| `WHOIS <nick>`, `USERHOST <nick>...` | |
| `CHATHISTORY <subcommand> ...` | See [History](#history) |
| `MOTD` | |
| `OPER` | Answers `381` to an operator, else `491`: the status comes with the account |
| `KILL <nick> [reason]` | Server operators |
| `KLINE [time] <nick, address or range> [reason]` | Server operators. The time is in minutes, or has a unit: `m`, `h` or `d` |
| `UNKLINE <address or range>` | Server operators |
| `STATS k` | Server operators. Lists bans as `216 <nick> K <range> :<details>` |

## Accounts

Logging in, normally between `CAP REQ` and `CAP END`:

```text
C: AUTHENTICATE PLAIN
S: AUTHENTICATE +
C: AUTHENTICATE <base64 of NUL, account, NUL, password>
S: :irc.relayirc.local 900 alice alice!~alice@127.0.0.1 alice :You are now logged in as alice
S: :irc.relayirc.local 903 alice :Login successful
```

Responses of 400 bytes or more are split into lines of 400; a shorter line, or `+`, ends them.

Creating an account is answered with `REGISTER SUCCESS <account> <text>` and `900`, or with
`FAIL REGISTER <code> <account> <text>`. The codes are `COMPLETE_CONNECTION_REQUIRED`,
`ALREADY_AUTHENTICATED`, `ACCOUNT_NAME_MUST_BE_NICK`, `ACCOUNT_EXISTS`, `WEAK_PASSWORD` (under 8 bytes),
`UNACCEPTABLE_PASSWORD` (over 300) and `TEMPORARILY_UNAVAILABLE`.

To change a password, a client sends the current one and, within two minutes, the new one:

```text
C: PASSWD :old password
S: :irc.relayirc.local PASSWD CONTINUE alice :Now send the new password in the same way
C: PASSWD :new password
S: :irc.relayirc.local PASSWD SUCCESS alice :Password changed
```

All other devices of the account are then disconnected. Failures are answered with `FAIL PASSWD`, with the
additional codes `NOT_LOGGED_IN` and `WRONG_PASSWORD`. The latter counts as a failed login. Up to version
0.1.0, the server did not ask for the current password.

A nickname that belongs to an account gives `433` to everyone else. During registration, that is only
decided at the end, as a login may follow.

Three failed logins end the connection. Each address, or /64 network for IPv6, has ten failed logins,
registrations and password changes per ten minutes.

### Several devices

A client that logs in to an account that is online becomes another device of the same user, up to ten in
all. More are disconnected with `Too many devices`.

- `001` names the user's current nickname, whatever the client asked for. Between `005` and the message of
  the day, the server sends a `JOIN` with topic, names and recent messages for each channel the user is in.
  A client can thus wait for `376` before it joins channels, and then see what has changed while it was
  offline.
- Everything sent to the user goes to all devices. `PRIVMSG`, `NOTICE` and `TAGMSG` from one device are also
  sent to the others, with the user's own prefix. The sending device gets a copy only with `echo-message`.
- A guest who logs in after registration first receives `PART` for each channel and `NICK`, then the same
  as above. The server then tries to join the guest's channels as the user.
- Others see a single user, with the address of the first device. Channel bans apply to that address.
- `KILL`, and `KLINE` with a nickname, act on all devices.

## History

Only on a server with a database. Channel messages (`PRIVMSG` and `NOTICE`) are kept for the accounts that
have joined the channel, until they `PART` or are kicked, or have been away for 30 days. After a `JOIN`, or
a login while in the channel, the server sends what the account has not received yet:

```text
S: :irc.relayirc.local BATCH +history1 chathistory #lobby
S: @batch=history1;msgid=1;time=2026-01-01T12:00:00.000Z :bob!~bob@127.0.0.1 PRIVMSG #lobby :hi alice
S: :irc.relayirc.local BATCH -history1
```

Each tag requires its capability. Without `server-time`, the text starts with the time instead, as in
`[01-01 12:00 UTC] hi alice`.

A device that joins others gets the last 50 messages of each channel, as it may have missed some that the
others received. A message counts as received, also for `+D`, once any device has it.

To find out what has arrived, the server sends logged-in clients `PING :<number>` after such messages, at
most about once per second. Messages count as received once the client answers `PONG :<number>`. If the
connection ends before that, they are sent again with the same `msgid`, so clients can drop duplicates.

### Private messages

`PRIVMSG` and `NOTICE` between two accounts are kept if both have turned that on with `HISTORY`, for the
shorter of their times. `SEEN` deletes them once both have received them. The answer is a
[standard reply](https://ircv3.net/specs/extensions/standard-replies):

```text
C: HISTORY 12h
S: :irc.relayirc.local NOTE HISTORY ON alice 12h :Private messages are stored for 12h, ...
C: HISTORY OFF
S: :irc.relayirc.local NOTE HISTORY OFF alice :Your private messages are not stored on the server
```

Failures are `FAIL HISTORY` with `NOT_LOGGED_IN`, `INVALID_PARAMS` or `TEMPORARILY_UNAVAILABLE`.

A message to an account that is offline is then stored and answered with `301`, rather than `401`. If the
account is online under another nickname, the message goes there.

After the message of the day, the server sends each conversation with missed messages as a `chathistory`
batch named after the other person. It includes one's own messages, sent to that person. Both appear under
their current nicknames, or the account's name if offline.

### Requesting messages

Clients with `draft/chathistory` request messages themselves, following the
[IRCv3 draft](https://ircv3.net/specs/extensions/chathistory):

```text
C: CHATHISTORY LATEST #lobby * 50
C: CHATHISTORY BEFORE #lobby msgid=1767268800000000 50
S: @draft/chathistory-end :irc.relayirc.local BATCH +history2 chathistory #lobby
```

The subcommands are `LATEST`, `BEFORE`, `AFTER`, `AROUND`, `BETWEEN` and `TARGETS`, with `msgid=` or
`timestamp=`. A reply has at most 100 messages, and `draft/chathistory-end` if there are no more.

The target may also be a nickname or account, for a stored conversation with it, and `TARGETS` lists these.
Messages that none of the account's devices has received are tagged `relayirc/missed`.

Only members who are logged in can request messages of a channel, and only those sent since their account joined the
channel. Everyone else gets `FAIL CHATHISTORY INVALID_TARGET`. Missed messages that are not requested still
count as missed, so they are not deleted under `+D`, and are sent to the account's next client without the
capability.

### Searching

```text
C: SEARCH in=#lobby;from=bob;text=late\slunch;limit=20
S: :irc.relayirc.local BATCH +search1767268860000000 soju.im/search
S: @batch=search1767268860000000;msgid=1767268800000000;time=2026-01-01T12:00:00.000Z :bob!~bob@127.0.0.1 PRIVMSG #lobby :A late lunch?
S: :irc.relayirc.local BATCH -search1767268860000000
```

This follows the [extension](https://codeberg.org/emersion/soju/src/branch/master/doc/ext/search.md) of the soju
bouncer. The attributes are written and escaped like message tags, and all must fit:

- `in`: a channel that the user is in, or a person. Without it, all of the account's channels and conversations.
- `from`: a nickname at the time of the message, the present nickname of its author, or an account.
- `text`: words that each occur in the message, in any order and case, also within other words.
- `after`, `before`: times as in the `time` tag, inclusive. With `after`, the oldest messages are found first
  if there are too many, otherwise the latest.
- `limit`: up to 100, by default 50.

Only messages are found that `CHATHISTORY` would show. The order is from old to new. Problems are reported with
`FAIL SEARCH` and `INVALID_PARAMS`, `NOT_LOGGED_IN` or `INTERNAL_ERROR`. The last one includes a second search
within a second, counted per user.

### Replies, reactions and typing

All client-only tags are relayed. `+reply` and `+typing` are IRCv3 standards and reactions a draft. They are used by the included clients:

```text
C: @+reply=1767268800000000 PRIVMSG #lobby :in ten minutes
C: @+reply=1767268800000000;+draft/react=👍 TAGMSG #lobby
C: @+reply=1767268800000000;+draft/unreact=👍 TAGMSG #lobby
C: @+typing=active TAGMSG #lobby
```

`+reply`, `+draft/react` and `+draft/unreact` are stored with a message if their values have at most
64 bytes. A `TAGMSG` is stored only if it has `+reply` and one of the other two. It is replayed to
clients with `draft/event-playback`, with its `msgid`; the newest one for each person and emoji counts. The
server does not check that the message answered exists. `+draft/reply`, the older name of `+reply`, is treated
the same, and the included clients understand both.

### Several lines

Follows the draft [multiline](https://ircv3.net/specs/extensions/multiline) specification. A message with
line breaks is a batch, and one message in every other way: it has one ID, and is stored, found, edited and
deleted as a whole.

```text
C: BATCH +1 draft/multiline #rust
C: @batch=1 PRIVMSG #rust :Two things:
C: @batch=1 PRIVMSG #rust :this is a long
C: @batch=1;draft/multiline-concat PRIVMSG #rust : line
C: BATCH -1
```

Tags for the message, such as `+reply`, `+draft/edit` or `label`, go on the first command, and the server puts
`msgid`, `time` and `account` there too. The text has up to 4096 bytes and 24 lines, counting those that
continue others. Each line counts for the rate limit. A connection can have one open batch.

Clients without `draft/multiline`, `batch` and `message-tags` get a message for each line that is not blank.
Only the first has the ID and the client's tags, so they can only tell about that one if it is deleted. A single
message that becomes too long with the sender's name in front is divided in the same way, instead of cut off.

The codes for `FAIL BATCH` are `MULTILINE_INVALID`, `MULTILINE_INVALID_TARGET`, `MULTILINE_MAX_LINES` and
`MULTILINE_MAX_BYTES`. What remains of such a batch is ignored.

## Editing and deleting

```text
C: @+draft/edit=1767268800000000 PRIVMSG #lobby :a better text
S: @msgid=1767268860000000;+draft/edit=1767268800000000 :alice!~alice@127.0.0.1 PRIVMSG #lobby :a better text
C: REDACT #lobby 1767268800000000 :off topic
S: @msgid=1767268920000000 :alice!~alice@127.0.0.1 REDACT #lobby 1767268800000000 :off topic
```

`REDACT` follows the IRCv3 draft for message redaction. There is no such draft for editing; `+draft/edit` comes
from an [earlier proposal](https://gist.github.com/DanielOaks/eb88a1a9652f7fd3bbdeebac630ad1c9), in which every
client checks by itself who may edit. Here, the server does, and says so with `relayirc/edit`. Without that
capability, clients should treat the tag with suspicion, since other servers pass it on from anyone.

- Only its author can edit a message: the same session, or the same account. Operators of the channel and of
  the server can delete any message in a channel. In private, only the author can.
- Both work for a day, for the latest 50,000 messages on the server, and for as long as a message is in the
  history if its author was logged in. The server remembers who sent a message to whom for that, in memory,
  but not the text.
- The `msgid` of an edit can be used like that of the original. `REDACT` always names the original; clients
  without `relayirc/edit` get another one for each edit, as they have shown those as messages.
- Reactions cannot be deleted in this way, only taken back.

Problems are reported with `FAIL REDACT` and `INVALID_TARGET`, `UNKNOWN_MSGID` or `REDACT_FORBIDDEN`, or with
`FAIL PRIVMSG` and `UNKNOWN_MSGID` or `EDIT_FORBIDDEN`, then the target and the message ID.

A deleted message is removed from the history, with its reactions. An edited one is replaced, and tagged
`relayirc/edited` with the `msgid` of the last edit. Each change is also stored as an entry of its own, which
counts towards the limits of `CHATHISTORY`, so that clients can update what they already have. Only clients with
the capability get these entries. Others are sent an edit they have missed only if they have the old text, and
do not use `CHATHISTORY`.

## Server operators

Accounts named when the server is started. They receive `MODE <nick> +o` and `381` after the welcome, or
on logging in later. Each may act in any channel as if an operator of it, without being a member, and may
join despite `+i`, `+k`, `+l` and `+b`. `WHO` and `USERHOST` mark them with `*`, and `WHOIS` with `313`.

`KLINE` with a nickname bans the user's address, or the /64 network for IPv6. Ranges must be /8 or smaller
for IPv4, and /16 for IPv6. `KLINE` and `UNKLINE` are answered with a `NOTICE`. A banned client receives
`465` and `ERROR :Banned: <reason>` on connecting, before any other reply. On TLS ports, this follows the
handshake.

## Images

With accounts and the web client, `005` has `relayirc/IMAGES=<bytes>`, the size of the largest image accepted.
With `--web-url`, it also has `relayirc/WEB=<url>`, the address of the web client, which ends with a slash; `images`
is relative to it. Clients should insist on `https`, unless the server is on the same machine.

A client that is logged in asks for a permit, and sends the image to the address of the web client:

```text
C: UPLOAD
S: :irc.relayirc.local UPLOAD 5f0c7a...

POST /images HTTP/1.1
Authorization: Bearer 5f0c7a...
Content-Length: 48213
```

The answer is `201` with the image's ID, or an error with an explanation as plain text: `403` without a valid
permit, `411` without a length, `413` if it is too large, `415` unless it is PNG, JPEG, GIF or WebP, `507` if the
account or the server has no more space. A permit works once, for 60 seconds, and an account can have ten.
`FAIL UPLOAD` comes with `ACCOUNT_REQUIRED` or `TRY_AGAIN`.

`GET /images/<id>` returns the image to anyone, until it is deleted. To share it, send a message with that address. When
the message is deleted, so are the images in it that its author has uploaded.

The server stores what it gets, including what a file says about its origin. Clients should remove that.

## Keys

With accounts, `005` has `relayirc/KEYS`, and the server passes on public keys of devices, for encryption between
them. They are for Olm, as implemented by [vodozemac](https://github.com/matrix-org/vodozemac). Keys (32 bytes) and
signatures (64 bytes) are in base64 without padding. All of this requires a login.

| Command | Answer | |
|---|---|---|
| `KEYS PUBLISH <device> <signing> <fallback> <signature>` | `KEYS COUNT <device> <n>` | Adds this device, or renews it. `device` is its Curve25519 identity key, `signing` its Ed25519 key, `n` how many one-time keys the server has |
| `KEYS ADD <key> <signature> [<key> <signature>...]` | `KEYS ADDED <device> <n>` | Adds one-time keys for the device published on this connection, up to 50 |
| `KEYS LIST <account>` | `KEYS DEVICE <account> <device> <signing>` for each, `KEYS END <account>` | |
| `KEYS GET <account>` | The same, with `<key> <signature>` at the end | Also gives a key to start a conversation with each device, except the one that asks: a one-time key, or else the fallback key |
| `KEYS REMOVE <device>` | `KEYS REMOVED <device>` | Removes one of one's own devices |

The server also sends `KEYS COUNT` when a device is running out of one-time keys. An account has up to ten devices;
another one replaces the one not seen for longest. Devices not seen for 90 days are removed.

A signature is over this text, with the account in lower case as in IRC (`{}|^` for `[]\~`):

```text
relayirc key 1
<account>
<device>
<key>
```

Clients must check the signatures, because the server does not. They do not show that a device belongs to a person:
a dishonest server could make up a device. Only comparing keys in another way can rule that out.

`FAIL KEYS` comes with `ACCOUNT_REQUIRED`, `INVALID_PARAMS` or `UNKNOWN_DEVICE`.

## Encrypted messages

A message is sent as a copy for each device of both accounts, except the one that sends it. Copies are divided
into parts, and leave together:

```text
C: ENCRYPTED PART <device> <part>
C: ENCRYPTED PART <device> <part>
C: ENCRYPTED SEND <reference> <account>
S: :irc.relayirc.local ENCRYPTED SENT <reference> <msgid>
```

Each device receives only its own copy, in parts that may be divided differently. The last line has the usual tags:

```text
S: :irc.relayirc.local ENCRYPTED PART <part>
S: @msgid=1767268860000000 :alice!~alice@host ENCRYPTED MESSAGE <to> <from> <device>
```

`to` and `from` are accounts, and `device` is the one that has sent it. Parts count as a fifth of a message for the rate
limit. Connections that have not published keys get a `PRIVMSG` with a notice instead. `REDACT` works as usual.

`FAIL ENCRYPTED <code> <reference>` means that nobody got the message:

| Code | |
|---|---|
| `DEVICES_CHANGED` | A device was left out or does not exist. Get the keys again and repeat |
| `NO_DEVICES` | The account has no device with keys |
| `OFFLINE` | Nobody is logged in to the account. These messages are not stored |
| `TOO_LONG` | A copy is longer than 12000 characters |
| `ACCOUNT_REQUIRED`, `UNKNOWN_DEVICE`, `INVALID_PARAMS` | Log in, or publish the keys of this device first; or a mistake |

A copy is the type of the Olm message (`0` or `1`), followed by the message in base64 without padding. Sessions are
of version 1. Inside is a JSON object, followed by spaces up to a multiple of 64 bytes:

| Field | |
|---|---|
| `from`, `to` | Accounts, in lower case as above |
| `device` | The device that this copy is for |
| `text` | As in a `PRIVMSG`, with formatting codes and line breaks |
| `reply` | The `msgid` of the message that this one answers, or empty |

Clients must check that `from`, `to` and `device` are what the server says, and must not keep anything of a message
where they are not.

## Link previews

With `--link-previews`, `005` has `relayirc/PREVIEWS`. A client that is logged in can ask about a link, with a
reference of its own choice, up to 30 characters:

```text
C: PREVIEW 1 https://www.rust-lang.org/
S: :irc.relayirc.local PREVIEW 1 HOST :rust-lang.org
S: :irc.relayirc.local PREVIEW 1 TITLE :Rust Programming Language
S: :irc.relayirc.local PREVIEW 1 DESCRIPTION :A language empowering everyone to build ...
S: :irc.relayirc.local PREVIEW 1 END
```

`HOST` is where the page was found after any redirects. `DESCRIPTION` may be missing. If there is nothing to
show, for whatever reason, only `END` is sent. Answers can come in another order than the questions. At most 30
pages a minute are opened for a user; answers already known do not count. `FAIL PREVIEW` comes with
`ACCOUNT_REQUIRED` or `INVALID_PARAMS`.

## Channel modes

New channels start as `+nt`, with `+H` and `+D` as configured on the server.

| Mode | Meaning |
|---|---|
| `+o <nick>` | Operator |
| `+v <nick>` | Voice: may speak under `+m` or a ban |
| `+b <mask>` | Ban from joining and speaking. Without a mask, lists bans |
| `+e <mask>` | Exception: bans do not concern those who match. Without a mask, lists exceptions |
| `+i` | Invitation required. An invitation works once. It also overrides `+k`, but neither a ban nor `+l` |
| `+I <mask>` | Those who match may join despite `+i`, any number of times. Overrides nothing else. Without a mask, lists them |
| `+m` | Only operators and voiced members may speak |
| `+n` | Only members may speak |
| `+s` | Secret: hidden from everyone but members and server operators |
| `+k <password>` | Password for joining, up to 30 characters without commas. Only members and server operators see it; others see `*` |
| `+l <number>` | The most members there may be |
| `+t` | Only operators may change the topic |
| `+r` | Registered to the account of the operator who set it. `-r`: the owner |
| `+a <account>` | Permanent operator. Only the owner can change it. Without an account, lists them |
| `+H <time>` | Keep messages for `1m` to `7d`, at most 500. `-H` keeps none |
| `+D` | Delete kept messages once every account they are kept for has received them |

`r` and `a` exist only on a server with a database. `H` and `D` exist only on a server with history, and apply to messages sent after the change.

Outsiders get the same answers about a secret channel as about one that does not exist. They can still join it
if they know its name, and `JOIN` then tells them why if they may not.

Masks take the form `nick!user@host` with `*` and `?`. Short forms are expanded: `bob` becomes
`bob!*@*`. Each of the lists `b`, `e` and `I` has up to 100, and anyone who may see the channel can read them.
A nickname proves nothing unless it belongs to an account, as others may take it.

A channel ceases to exist when its last member leaves, and its modes with it, except `H` and
`D`, which are remembered for 30 days. Kept messages remain.
Operator status is not passed on.

A registered channel keeps its name, modes, topic and lists of masks, including its password, which is not encrypted. Its owner and permanent operators become
operators on joining, and may join despite `+i`, `+k`, `+l` and `+b`; nobody else becomes one by being first. An
account can own 20 channels, with 20 permanent operators each. A channel unused for 90 days is released.

## Numeric replies

| Code | Name | | Code | Name |
|---|---|---|---|---|
| 001 | `RPL_WELCOME` | | 329 | `RPL_CREATIONTIME` |
| 002 | `RPL_YOURHOST` | | 331 | `RPL_NOTOPIC` |
| 003 | `RPL_CREATED` | | 332 | `RPL_TOPIC` |
| 004 | `RPL_MYINFO` | | 333 | `RPL_TOPICWHOTIME` |
| 005 | `RPL_ISUPPORT` | | 341 | `RPL_INVITING` |
| 221 | `RPL_UMODEIS` | | 352 | `RPL_WHOREPLY` |
| 301 | `RPL_AWAY` | | 353 | `RPL_NAMREPLY` |
| 302 | `RPL_USERHOST` | | 354 | `RPL_WHOSPCRPL` |
| 305, 306 | `RPL_UNAWAY`, `RPL_NOWAWAY` | | 346–349 | `RPL_INVITELIST`, `RPL_EXCEPTLIST` and their ends |
| 311 | `RPL_WHOISUSER` | | 366 | `RPL_ENDOFNAMES` |
| 312 | `RPL_WHOISSERVER` | | 367 | `RPL_BANLIST` |
| 315 | `RPL_ENDOFWHO` | | 368 | `RPL_ENDOFBANLIST` |
| 317 | `RPL_WHOISIDLE` | | 372 | `RPL_MOTD` |
| 318 | `RPL_ENDOFWHOIS` | | 375 | `RPL_MOTDSTART` |
| 319 | `RPL_WHOISCHANNELS` | | 376 | `RPL_ENDOFMOTD` |
| 321-323 | `RPL_LISTSTART`, `RPL_LIST`, `RPL_LISTEND` | | 671 | `RPL_WHOISSECURE` |
| 324 | `RPL_CHANNELMODEIS` | | 900 | `RPL_LOGGEDIN` |
| 330 | `RPL_WHOISACCOUNT` | | 903 | `RPL_SASLSUCCESS` |
| 216, 219 | `RPL_STATSKLINE`, `RPL_ENDOFSTATS` | | 908 | `RPL_SASLMECHS` |
| 313 | `RPL_WHOISOPERATOR` | | 910, 911 | `RPL_AUTOOPLIST`, `RPL_ENDOFAUTOOPLIST` |
| 381 | `RPL_YOUREOPER` | | 730, 731 | `RPL_MONONLINE`, `RPL_MONOFFLINE` |
| | | | 732, 733 | `RPL_MONLIST`, `RPL_ENDOFMONLIST` |

## Errors

| Code | Name | Cause |
|---|---|---|
| 401 | `ERR_NOSUCHNICK` | No such user |
| 403 | `ERR_NOSUCHCHANNEL` | No such channel, or an invalid name |
| 404 | `ERR_CANNOTSENDTOCHAN` | Blocked by `+n`, `+m` or a ban |
| 405 | `ERR_TOOMANYCHANNELS` | Already in 50 channels |
| 407 | `ERR_TOOMANYTARGETS` | More than 4 targets; the first 4 are delivered |
| 409 | `ERR_NOORIGIN` | `PING` without a token |
| 410 | `ERR_INVALIDCAPCMD` | Unknown `CAP` subcommand |
| 411, 412 | `ERR_NORECIPIENT`, `ERR_NOTEXTTOSEND` | Incomplete message |
| 417 | `ERR_INPUTTOOLONG` | Line over the limit; it was ignored |
| 421 | `ERR_UNKNOWNCOMMAND` | |
| 431, 432, 433 | `ERR_NONICKNAMEGIVEN`, `ERR_ERRONEUSNICKNAME`, `ERR_NICKNAMEINUSE` | |
| 441 | `ERR_USERNOTINCHANNEL` | The target of `KICK` or `MODE` is not a member |
| 442, 443 | `ERR_NOTONCHANNEL`, `ERR_USERONCHANNEL` | |
| 451 | `ERR_NOTREGISTERED` | |
| 461 | `ERR_NEEDMOREPARAMS` | |
| 462 | `ERR_ALREADYREGISTERED` | `USER` or `PASS` after registration |
| 464 | `ERR_PASSWDMISMATCH` | Also disconnects |
| 465 | `ERR_YOUREBANNEDCREEP` | Banned from the server; also disconnects |
| 471 | `ERR_CHANNELISFULL` | `+l` |
| 472 | `ERR_UNKNOWNMODE` | |
| 473, 474 | `ERR_INVITEONLYCHAN`, `ERR_BANNEDFROMCHAN` | |
| 475 | `ERR_BADCHANNELKEY` | Missing or wrong password |
| 478 | `ERR_BANLISTFULL` | |
| 481 | `ERR_NOPRIVILEGES` | For server operators only |
| 482 | `ERR_CHANOPRIVSNEEDED` | Not an operator, or not the owner |
| 491 | `ERR_NOOPERHOST` | `OPER`, without an operator's account |
| 904 | `ERR_SASLFAIL` | Login refused or not available |
| 905, 906, 907 | `ERR_SASLTOOLONG`, `ERR_SASLABORTED`, `ERR_SASLALREADY` | |
| 696 | `ERR_INVALIDMODEPARAM` | Invalid parameter for `+H`, `+k` or `+l` |
| 734 | `ERR_MONLISTFULL` | |
| 501, 502 | `ERR_UMODEUNKNOWNFLAG`, `ERR_USERSDONTMATCH` | |

## Disconnection

The server's last line is `ERROR :<reason>`: `Quit: ...`, `Ping timeout`, `Max SendQ exceeded`,
`Registration timeout`, `Bad password`, `Too many failed logins`, `Too many devices`, `Replaced by the account owner`,
`Password changed`, `Killed by <nick>: ...`, `Banned: ...`, `Line too long`, `Server full` or `Server shutting down`.
