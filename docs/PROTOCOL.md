# Protocol

```text
[@tags] [:prefix] <COMMAND> [params...] [:trailing]\r\n
```

A bare `\n` is also accepted. Text must be UTF-8 (`UTF8ONLY`); other messages are ignored with a
`NOTICE` to the sender.

## Limits

| | |
|---|---|
| Line, without `message-tags` | 512 bytes, including CRLF |
| Line, with `message-tags` | 4096 bytes in total, of which 512 for everything after the tags |
| Nickname / username / channel name | 30 / 10 / 50 bytes |
| Topic / kick reason | 300 / 200 bytes, then truncated |
| Channels per client | 50 |
| Bans per channel | 100 |
| Targets per message | 4 |
| Mode parameters per command | 3 |

The 512-byte limit still applies after the tags because the message may be relayed to clients without
the capability. Relayed messages gain a prefix and are truncated to 512 bytes if necessary, never in
the middle of a character.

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
| `sasl` | Login with `AUTHENTICATE`; only `PLAIN`. Requires accounts |
| `draft/account-registration` | The server accepts `REGISTER`. Requires accounts |

`sasl` and `draft/account-registration` are offered only if the server has a database and the client uses TLS or a loopback address.

## Commands

| Command | Notes |
|---|---|
| `PASS <password>` | Before registration, if the server has a password |
| `NICK <nick>` | |
| `USER <user> <mode> <unused> <realname>` | Shown as `~user`, since it is not verified |
| `AUTHENTICATE <mechanism or data>` | Before or after registration |
| `REGISTER <account> <email> <password>` | The account is `*` or the current nickname; the email is ignored |
| `PASSWD <new password>` | Changes the password of the account one is logged in to. Specific to RelayIRC |
| `PING <token>`, `PONG` | |
| `QUIT [reason]` | |
| `JOIN <#a[,#b]>` | `JOIN 0` leaves every channel. The creator becomes operator |
| `PART <#a[,#b]> [reason]` | |
| `TOPIC <#channel> [text]` | Empty text clears the topic |
| `KICK <#channel> <nick[,nick]> [reason]` | Operators |
| `INVITE <nick> <#channel>` | Members; operators if `+i` |
| `MODE <#channel> [modes] [params]` | Operators, except to view |
| `MODE <nick> [modes]` | Only for oneself; `i` hides from `WHO` |
| `PRIVMSG <target[,target]> <text>` | |
| `NOTICE <target[,target]> <text>` | Never answered with an error |
| `TAGMSG <target>` | |
| `LIST [#a[,#b]]`, `NAMES <#a[,#b]>` | |
| `WHO [#channel or mask]`, `WHOIS <nick>`, `USERHOST <nick>...` | |
| `MOTD` | |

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

`PASSWD` is answered in the same two forms, with `PASSWD` in place of `REGISTER` and the additional code
`NOT_LOGGED_IN`. It does not ask for the current password, so a logged-in session is enough to change it.
All other sessions of the account are disconnected.

A nickname that belongs to an account gives `433` to everyone else. The owner, once logged in, can take it
with `NICK` even if it is in use; the other session is disconnected.

Three failed logins end the connection. Each address, or /64 network for IPv6, has ten failed logins,
registrations and password changes per ten minutes.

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

To find out what has arrived, the server sends logged-in clients `PING :<number>` after such messages, at
most about once per second. Messages count as received once the client answers `PONG :<number>`. If the
connection ends before that, they are sent again with the same `msgid`, so clients can drop duplicates.

There is no command to request older messages.

## Channel modes

New channels start as `+nt`, with `+H` and `+D` as configured on the server.

| Mode | Meaning |
|---|---|
| `+o <nick>` | Operator |
| `+v <nick>` | Voice: may speak under `+m` or a ban |
| `+b <mask>` | Ban from joining and speaking. Without a mask, lists bans |
| `+i` | Invitation required. An invitation works once and does not override a ban |
| `+m` | Only operators and voiced members may speak |
| `+n` | Only members may speak |
| `+t` | Only operators may change the topic |
| `+H <time>` | Keep messages for `1m` to `7d`, at most 500. `-H` keeps none |
| `+D` | Delete kept messages once every account they are kept for has received them |

`H` and `D` exist only on a server with history, and apply to messages sent after the change.

Ban masks take the form `nick!user@host` with `*` and `?`. Short forms are expanded: `bob` becomes
`bob!*@*`.

A channel ceases to exist when its last member leaves, and its modes with it, except `H` and
`D`, which are remembered for 30 days. Kept messages remain.
Operator status is not passed on.

## Numeric replies

| Code | Name | | Code | Name |
|---|---|---|---|---|
| 001 | `RPL_WELCOME` | | 329 | `RPL_CREATIONTIME` |
| 002 | `RPL_YOURHOST` | | 331 | `RPL_NOTOPIC` |
| 003 | `RPL_CREATED` | | 332 | `RPL_TOPIC` |
| 004 | `RPL_MYINFO` | | 333 | `RPL_TOPICWHOTIME` |
| 005 | `RPL_ISUPPORT` | | 341 | `RPL_INVITING` |
| 221 | `RPL_UMODEIS` | | 352 | `RPL_WHOREPLY` |
| 302 | `RPL_USERHOST` | | 353 | `RPL_NAMREPLY` |
| 311 | `RPL_WHOISUSER` | | 366 | `RPL_ENDOFNAMES` |
| 312 | `RPL_WHOISSERVER` | | 367 | `RPL_BANLIST` |
| 315 | `RPL_ENDOFWHO` | | 368 | `RPL_ENDOFBANLIST` |
| 317 | `RPL_WHOISIDLE` | | 372 | `RPL_MOTD` |
| 318 | `RPL_ENDOFWHOIS` | | 375 | `RPL_MOTDSTART` |
| 319 | `RPL_WHOISCHANNELS` | | 376 | `RPL_ENDOFMOTD` |
| 321-323 | `RPL_LISTSTART`, `RPL_LIST`, `RPL_LISTEND` | | 671 | `RPL_WHOISSECURE` |
| 324 | `RPL_CHANNELMODEIS` | | 900 | `RPL_LOGGEDIN` |
| 330 | `RPL_WHOISACCOUNT` | | 903 | `RPL_SASLSUCCESS` |
| | | | 908 | `RPL_SASLMECHS` |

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
| 472 | `ERR_UNKNOWNMODE` | |
| 473, 474 | `ERR_INVITEONLYCHAN`, `ERR_BANNEDFROMCHAN` | |
| 478 | `ERR_BANLISTFULL` | |
| 482 | `ERR_CHANOPRIVSNEEDED` | |
| 904 | `ERR_SASLFAIL` | Login refused or not available |
| 905, 906, 907 | `ERR_SASLTOOLONG`, `ERR_SASLABORTED`, `ERR_SASLALREADY` | |
| 696 | `ERR_INVALIDMODEPARAM` | Invalid time for `+H` |
| 501, 502 | `ERR_UMODEUNKNOWNFLAG`, `ERR_USERSDONTMATCH` | |

## Disconnection

The server's last line is `ERROR :<reason>`: `Quit: ...`, `Ping timeout`, `Max SendQ exceeded`,
`Registration timeout`, `Bad password`, `Too many failed logins`, `Replaced by the account owner`,
`Password changed`, `Line too long`, `Server full` or `Server shutting down`.
