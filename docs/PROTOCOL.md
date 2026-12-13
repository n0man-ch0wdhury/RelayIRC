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
| `message-tags` | Raises the line limit, relays client-only (`+`) tags, enables `TAGMSG` |
| `server-time` | Adds a `time` tag to messages from users |
| `echo-message` | Returns the client's own messages to it |
| `multi-prefix` | Shows `@+` rather than only `@` in `NAMES` and `WHO` |

## Commands

| Command | Notes |
|---|---|
| `PASS <password>` | Before registration, if the server has a password |
| `NICK <nick>` | |
| `USER <user> <mode> <unused> <realname>` | Shown as `~user`, since it is not verified |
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

## Channel modes

New channels start as `+nt`.

| Mode | Meaning |
|---|---|
| `+o <nick>` | Operator |
| `+v <nick>` | Voice: may speak under `+m` or a ban |
| `+b <mask>` | Ban from joining and speaking. Without a mask, lists bans |
| `+i` | Invitation required. An invitation works once and does not override a ban |
| `+m` | Only operators and voiced members may speak |
| `+n` | Only members may speak |
| `+t` | Only operators may change the topic |

Ban masks take the form `nick!user@host` with `*` and `?`. Short forms are expanded: `bob` becomes
`bob!*@*`.

A channel ceases to exist when its last member leaves. Operator status is not passed on.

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
| 324 | `RPL_CHANNELMODEIS` | | | |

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
| 501, 502 | `ERR_UMODEUNKNOWNFLAG`, `ERR_USERSDONTMATCH` | |

## Disconnection

The server's last line is `ERROR :<reason>`: `Quit: ...`, `Ping timeout`, `Max SendQ exceeded`,
`Registration timeout`, `Bad password`, `Line too long`, `Server full` or `Server shutting down`.
