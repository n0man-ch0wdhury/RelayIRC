// Protocol and state of the web client, without any access to the page. Lines
// from the server go into `Client.receive`, and lines to send come out of the
// `send` callback.

import { coloured, marked, read, unfinished, write } from './format.js';

const WANTED_CAPS = [
  'message-tags', 'server-time', 'echo-message', 'multi-prefix', 'batch',
  'away-notify', 'extended-join', 'draft/chathistory', 'draft/event-playback',
  'invite-notify', 'setname', 'draft/message-redaction', 'relayirc/edit',
  'soju.im/search', 'draft/multiline',
];
const MAX_LINES = 2000;
/** While typing, others are told this often, and believe it for twice as long. */
const TYPING_EVERY = 3000;
/** Different reactions to one message. */
const MAX_EMOJI = 20;
/** Earlier messages to load on joining, and at a time after that. */
const FIRST_PAGE = 50;
const PAGE = 100;
/** Messages found by a search. */
const MAX_FOUND = 100;
const ACTION = '\x01ACTION ';

const TEXTS = ['message', 'action', 'notice'];

export const COMMANDS = {
  alert: ['[word]', 'be alerted to messages with this word or phrase, or list such words'],
  away: ['[reason]', 'mark yourself as away, or as back'],
  color: ['<colour> <text>', 'say something in a colour'],
  delete: ['[nick]', 'delete your latest message, or as an operator that of someone else'],
  edit: ['<text>', 'change your latest message'],
  help: ['', 'show this list'],
  history: ['[on|off|time] [seen]', 'store private messages on the server, if the other person does too'],
  ignore: ['[nick]', 'hide what someone writes, or list who is ignored'],
  invite: ['<nick> [#channel]', 'invite someone'],
  join: ['<#channel> [password]', 'join a channel'],
  kick: ['[#channel] <nick> [reason]', 'remove someone'],
  kill: ['<nick> [reason]', 'disconnect someone from the server'],
  kline: ['[[time] <nick|address> [reason]]', 'ban from the server, or list such bans'],
  list: ['', 'list channels'],
  me: ['<action>', 'describe an action'],
  mode: ['[target] [modes] [params]', 'show or change modes'],
  monitor: ['[nick]', 'be told when someone comes and goes, or list them'],
  msg: ['<target> [text]', 'send or open a private message'],
  mute: ['[conversation]', 'not be alerted to anything in a conversation; on the server page, list those'],
  nick: ['<nick>', 'change your nickname'],
  part: ['[#channel] [reason]', 'leave a channel or close a conversation'],
  passwd: ['<password>', 'change your password: first enter the current one, then the new one'],
  quit: ['[reason]', 'disconnect'],
  react: ['<emoji> [nick]', 'react to the latest message, or take it back'],
  register: ['<password>', 'create an account for your nickname'],
  reply: ['<nick> <text>', 'answer the latest message of someone'],
  search: ['<words>', 'find messages here; add from:nick for those of one person'],
  setname: ['<name>', 'change your real name'],
  topic: ['[#channel] [text]', 'show or change the topic'],
  typing: ['<on|off>', 'whether others see that you are typing'],
  unalert: ['<word>', 'no longer be alerted to this word'],
  unignore: ['<nick>', 'show again what someone writes'],
  unkline: ['<address>', 'lift a server ban'],
  unmonitor: ['<nick>', 'no longer be told'],
  unmute: ['[conversation]', 'be alerted to a conversation again'],
  whois: ['<nick>', 'look someone up'],
};

export function lower(name) {
  return name.replace(/[A-Z[\]\\~]/g, (c) =>
    ({ '[': '{', ']': '}', '\\': '|', '~': '^' })[c] ?? c.toLowerCase());
}

export const same = (a, b) => lower(a) === lower(b);

export const isChannel = (name) => /^[#&]/.test(name);

const TAG_ESCAPES = { ':': ';', s: ' ', r: '\r', n: '\n' };

/** Cuts characters in `unwanted` off the end. */
function trimEnd(text, unwanted) {
  let end = text.length;
  while (end > 0 && unwanted.includes(text[end - 1])) end -= 1;
  return text.slice(0, end);
}

export function parse(line) {
  let rest = trimEnd(line, '\r\n');
  const word = () => {
    const end = rest.indexOf(' ');
    const found = end < 0 ? rest : rest.slice(0, end);
    rest = end < 0 ? '' : rest.slice(end).replace(/^ +/, '');
    return found;
  };
  const tags = new Map();
  if (rest.startsWith('@')) {
    for (const tag of word().slice(1).split(';')) {
      const [key, ...value] = tag.split('=');
      tags.set(key, value.join('=').replace(/\\(.?)/g, (_, c) => TAG_ESCAPES[c] ?? c));
    }
  }
  const prefix = rest.startsWith(':') ? word().slice(1) : '';
  const command = word().toUpperCase();
  const params = [];
  while (rest) {
    if (rest.startsWith(':')) {
      params.push(rest.slice(1));
      break;
    }
    params.push(word());
  }
  return { tags, from: prefix.split('!')[0], isUser: prefix.includes('!'), command, params };
}

/** Builds a line. The last parameter may hold spaces. */
export function build(command, ...params) {
  const last = params.length - 1;
  const parts = params.map((param, i) => {
    if (/[\r\n\0]/.test(param)) throw new Error('A command must be a single line');
    const needsColon = param === '' || param.startsWith(':') || param.includes(' ');
    if (needsColon && i < last) throw new Error("Names cannot contain spaces or start with ':'");
    return needsColon ? `:${param}` : param;
  });
  return [command, ...parts].join(' ');
}

/** What a message answers. The second is the name from before the standard was final. */
const repliesTo = (tags) => tags.get('+reply') ?? tags.get('+draft/reply') ?? '';

/** Writes pairs in the form of message tags, without those that are empty. */
function joinTags(tags) {
  const escapes = { ';': '\\:', ' ': '\\s', '\\': '\\\\' };
  return Object.entries(tags).filter(([, value]) => value)
    .map(([key, value]) => `${key}=${value.replace(/[; \\]/g, (c) => escapes[c])}`).join(';');
}

/** Puts client-only tags in front of a command. */
function withTags(tags, line) {
  const joined = joinTags(tags);
  return joined ? `@${joined} ${line}` : line;
}

/** Removes formatting codes and characters that could disguise text. */
export const clean = (text) => read(text).text.replaceAll('\n', ' ');

/** Splits text so that each piece takes at most `limit` bytes, at spaces if possible. */
export function split(text, limit) {
  const pieces = chop(text, limit);
  return pieces.map((piece, i) => (i < pieces.length - 1 ? piece.trimEnd() : piece)).filter(Boolean);
}

/** The same, but the pieces together are exactly the text. */
function chop(text, limit) {
  const size = (s) => new TextEncoder().encode(s).length;
  const pieces = [];
  let piece = '';
  let used = 0;
  for (const char of text) {
    const bytes = size(char);
    if (used + bytes > limit) {
      const space = piece.lastIndexOf(' ');
      const cut = space > piece.length / 2 ? space + 1 : piece.length;
      pieces.push(piece.slice(0, cut));
      piece = piece.slice(cut);
      used = size(piece);
    }
    piece += char;
    used += bytes;
  }
  return [...pieces, piece];
}

/** Text with line breaks, without blank lines around it. */
function trimLines(text) {
  const lines = text.split('\n');
  while (lines.length && !lines[0].trim()) lines.shift();
  while (lines.length && !lines.at(-1).trim()) lines.pop();
  return lines.join('\n');
}

/** Whether `text` contains `nick` as a word of its own. */
export const mentions = (text, nick) => stands(lower(text), lower(nick), /[\p{L}\p{N}_\-[\]\\`^{}|]/u);

/** Whether `text` contains a word or phrase, which may be next to any sign. */
export const contains = (text, words) => stands(text.toLowerCase(), words.toLowerCase(), /[\p{L}\p{N}]/u);

/** Whether `what` is somewhere without a `part` of a longer word next to it. */
function stands(where, what, part) {
  for (let at = where.indexOf(what); what && at >= 0; at = where.indexOf(what, at + 1)) {
    if (!part.test(where[at - 1] ?? ' ') && !part.test(where[at + what.length] ?? ' ')) return true;
  }
  return false;
}

const PUNCTUATION = ".,;:!?'*";

/** Splits text into strings and `{ url }` objects. Only http and https count. */
export function links(text) {
  const parts = [];
  let end = 0;
  for (const match of text.matchAll(/\bhttps?:\/\/[^\s<>"]+/gi)) {
    let url = trimEnd(match[0], PUNCTUATION);
    // A closing bracket belongs to the sentence, unless opened in the address.
    while (url.endsWith(')') && url.split(')').length > url.split('(').length) {
      url = trimEnd(url.slice(0, -1), PUNCTUATION);
    }
    if (!URL.canParse(url)) continue;
    parts.push(text.slice(end, match.index), { url });
    end = match.index + url.length;
  }
  parts.push(text.slice(end));
  return parts.filter((part) => part !== '');
}

/**
 * The addresses in a text that are of images on our own server, below `base`.
 * Others are not shown, as that would tell their servers who is reading.
 */
export function images(text, base) {
  const urls = links(text).map((part) => part.url).filter(Boolean);
  return [...new Set(urls)].filter((url) => url.startsWith(base) && /^[0-9a-f]{32}$/.test(url.slice(base.length)));
}

const cutWord = (text) => {
  const end = text.search(/\s/);
  return end < 0 ? [text, ''] : [text.slice(0, end), text.slice(end).trimStart()];
};
const inBrackets = (text) => (text ? ` (${text})` : '');

const listed = (names) => {
  const shown = names.length > 5 ? [...names.slice(0, 4), `${names.length - 4} others`] : names;
  return shown.length > 1 ? `${shown.slice(0, -1).join(', ')} and ${shown.at(-1)}` : shown[0];
};

/**
 * What all the coming and going amounts to: someone who joined and left again
 * is named once. The terminal client does the same in presence.rs.
 */
export function summary(changes) {
  const people = [];
  const byName = new Map();
  for (const { kind, nick, to } of changes) {
    let person = byName.get(lower(nick));
    if (!person) {
      person = { first: nick, nick, before: kind !== 'join', now: true, left: false };
      people.push(person);
      byName.set(lower(nick), person);
    }
    if (kind === 'rename') {
      byName.delete(lower(nick));
      byName.set(lower(to), person);
      person.nick = to;
    } else {
      person.now = kind === 'join';
      person.left ||= !person.now;
    }
  }
  const names = (fits) => people.filter(fits).map(({ nick }) => nick);
  const parts = [
    [names((p) => !p.before && p.now), 'joined'],
    [names((p) => p.before && p.now && p.left), 'left and came back'],
    [names((p) => !p.before && !p.now), 'joined and left'],
    [names((p) => p.before && !p.now), 'left'],
  ].filter(([all]) => all.length).map(([all, what]) => `${listed(all)} ${what}`);
  const renamed = people.filter((p) => p.before && p.now && !p.left)
    .map(({ first, nick }) => (first === nick ? `${nick} changed names and back` : `${first} is now ${nick}`));
  if (renamed.length) parts.push(listed(renamed));
  return parts.join('; ');
}

class Buffer {
  constructor(name, kind) {
    this.name = name;
    this.kind = kind; // 'server', 'channel' or 'query'
    this.lines = [];
    this.topic = '';
    this.joined = false;
    this.members = new Map(); // key -> { nick, status }
    this.namesComplete = true;
    this.unread = 0;
    this.highlight = false;
    this.awayShown = '';
    /** The first line that came while nobody was looking. */
    this.firstNew = null;
    /** IDs of the messages in `lines`, to recognize duplicates. */
    this.ids = new Set();
    /** Goes up when lines are added anywhere but at the end. */
    this.revision = 0;
    /** What has been asked for: 'latest', 'missed', 'older' or nothing. */
    this.loading = null;
    /** There are no older messages to ask for. */
    this.complete = false;
    /** The line about joining. What is fetched on joining goes before it. */
    this.joinLine = null;
    /** ID of the oldest message received, which may have been a reaction. */
    this.oldest = '';
    /** ID of a message -> emoji -> nick -> { nick, on, id }. */
    this.reactions = new Map();
    /** IDs of messages whose reactions have changed since they were drawn. */
    this.reacted = new Set();
    /** The line that the next message answers. */
    this.replying = null;
    /** The line that the next message is a new text for. */
    this.editing = null;
    /** Who is typing: nick -> { nick, until }. */
    this.typing = new Map();
    /** When we last said that we are typing, or 0. */
    this.toldTyping = 0;
  }
}

export class Client {
  /**
   * `options`: nick, password (of the account with that name), serverPassword,
   * channels, and `secure`, whether passwords can be sent without being
   * overheard.
   */
  constructor(options, send) {
    this.options = options;
    this.transmit = send;
    this.nick = options.nick;
    /** The nickname to have, if it becomes free. */
    this.wantedNick = options.nick;
    this.login = options.password ? { account: options.nick, password: options.password } : null;
    this.channels = [...options.channels];
    /** People whose messages are hidden, by name. */
    this.ignored = new Map((options.ignored ?? []).map((nick) => [lower(nick), nick]));
    /** Words to be alerted to, by their lower case. */
    this.alerts = new Map((options.alerts ?? []).map((word) => [word.toLowerCase(), word]));
    /** Conversations that never alert, by name. */
    this.muted = new Map((options.muted ?? []).map((name) => [lower(name), name]));
    /** People we want to hear about, by name, and whether they are online. */
    this.monitored = new Map((options.monitored ?? []).map((nick) => [lower(nick), { nick, online: null }]));
    /** Whether to tell others that we are typing. */
    this.tellTyping = options.typing !== false;
    /** What was searched for last, until the user is done with it. See `startSearch`. */
    this.search = null;
    /** Whether the user sees what arrives in the active buffer. */
    this.watching = () => false;
    /** Called with what may be worth a notification: a buffer and a line. */
    this.onAlert = () => {};
    this.server = new Buffer('Server', 'server');
    this.buffers = [this.server];
    this.active = this.server;
    this.away = null;
    /** Why there is no point in connecting again, if so. */
    this.refused = null;
    this.everRegistered = false;
    this.lineId = 0;
    this.newPassword = null;
    /** What is behind links, as promises by address. See `preview`. */
    this.previews = new Map();
    /** Links to ask about, and the one that the server is looking at. */
    this.curious = [];
    this.asked = null;
    this.rejoining = new Set();
    /** Passwords of channels, by name, for joining again. Never saved. */
    this.keys = new Map();
    /** We have been in our channels before. */
    this.returning = false;
    this.reset();
  }

  reset() {
    this.registered = false;
    this.account = null;
    this.caps = new Set();
    this.offered = new Set();
    this.absent = new Set();
    /** Other names that ignored people have taken, and the name ignored. */
    this.aliases = new Map();
    this.askedWho = new Set();
    this.inWhois = false;
    /** Entries received of a list of bans or exceptions. */
    this.masks = 0;
    /**
     * While the server may still tell us about channels that our other devices
     * are in: the channels we want, in lower case.
     */
    this.starting = null;
    /** Batches of earlier messages being received, by name. */
    this.batches = new Map();
    /** What a message of several lines may have, if the server accepts those. */
    this.multiline = null;
    this.limits = { bytes: Infinity, lines: Infinity };
    this.batchId = 0;
    /** Searches that the server has yet to answer, in order. */
    this.searches = [];
    this.canMonitor = false;
    /** Bytes in an image that can be shared, or 0. */
    this.imageSize = 0;
    /** The server tells what is behind links. */
    this.hasPreviews = false;
    /** Those who wait for a permit to upload one, in order. */
    this.permits = [];
    this.status = [['o', '@'], ['v', '+']];
    this.alwaysParam = 'bk';
    this.setParam = 'l';
  }

  // --- Connection

  opened() {
    this.reset();
    if (this.options.serverPassword) this.send('PASS', this.options.serverPassword);
    this.send('CAP', 'LS', '302');
  }

  closed() {
    const was = this.registered;
    this.registered = false;
    for (const search of this.searches.splice(0)) this.endSearch(search, 'Disconnected');
    for (const { reject } of this.permits.splice(0)) reject(new Error('Disconnected'));
    for (const { url, resolve } of [this.asked, ...this.curious.splice(0)].filter(Boolean)) {
      this.previews.delete(url);
      resolve(null);
    }
    this.asked = null;
    // Channels being joined again must not take the focus.
    for (const b of this.buffers) if (b.joined) this.rejoining.add(lower(b.name));
    for (const buffer of this.buffers) {
      if (was && (buffer.joined || buffer === this.server || buffer === this.active)) {
        this.event(buffer, 'Disconnected');
      }
      buffer.joined = false;
      buffer.loading = null;
      buffer.members.clear();
      buffer.typing.clear();
      buffer.toldTyping = 0;
    }
  }

  /** After the capabilities and login are settled, which protects our nickname. */
  register() {
    if (this.registered || this.refused) return;
    this.send('NICK', this.nick);
    this.send('USER', 'web', '0', '*', this.options.nick);
    this.send('CAP', 'END');
  }

  get canShare() {
    return this.registered && this.imageSize > 0 && this.account !== null;
  }

  /**
   * Whether to ask the server about links in a conversation. Not in private
   * ones: their links are often meant for one person, or work only once.
   */
  canPreview(buffer) {
    return this.registered && this.hasPreviews && this.account !== null && buffer.kind === 'channel';
  }

  /** Resolves to `{ host, title, description }` of a page, or to null. */
  preview(url) {
    let known = this.previews.get(url);
    if (!known) {
      // Too long for a line, along with the rest of the command.
      if (new TextEncoder().encode(url).length > 400) return Promise.resolve(null);
      known = new Promise((resolve) => { this.curious.push({ url, resolve, found: {} }); });
      this.previews.set(url, known);
      this.askNext();
    }
    return known;
  }

  /** One at a time, so that messages do not have to wait behind many of these. */
  askNext() {
    if (this.asked || !this.curious.length) return;
    this.asked = this.curious.shift();
    this.send('PREVIEW', 'link', this.asked.url);
  }

  previewed(part, text) {
    if (!this.asked) return;
    const { resolve, found } = this.asked;
    if (part !== 'END') {
      found[part.toLowerCase()] = clean(text);
      return;
    }
    this.asked = null;
    resolve(found.host && found.title ? found : null);
    this.askNext();
  }

  /** Asks to upload an image. Resolves to what the server wants to see then. */
  permit() {
    return new Promise((resolve, reject) => {
      this.permits.push({ resolve, reject });
      this.send('UPLOAD');
    });
  }

  send(command, ...params) {
    this.transmit(build(command, ...params));
  }

  // --- Buffers

  find(name) {
    return this.buffers.find((b) => b !== this.server && same(b.name, name));
  }

  open(name) {
    let buffer = this.find(name);
    if (!buffer) {
      buffer = new Buffer(clean(name), isChannel(name) ? 'channel' : 'query');
      this.buffers.push(buffer);
    }
    return buffer;
  }

  show(buffer) {
    // Whoever leaves has seen what was new.
    if (buffer !== this.active && !this.active.unread) this.active.firstNew = null;
    this.active = buffer;
    this.seen();
  }

  /** The user is looking at the active buffer. */
  seen() {
    this.active.unread = 0;
    this.active.highlight = false;
  }

  close(buffer) {
    const index = this.buffers.indexOf(buffer);
    if (index < 1) return;
    this.buffers.splice(index, 1);
    if (this.active === buffer) this.show(this.buffers[Math.min(index, this.buffers.length - 1)]);
  }

  /** `kind`: message, action, notice, event, info or error. */
  add(buffer, kind, text, details = {}) {
    const line = this.line(kind, text, details);
    buffer.lines.push(line);
    if (line.msgid) buffer.ids.add(line.msgid);
    if (buffer.lines.length > MAX_LINES) {
      // It can be loaded again.
      buffer.ids.delete(buffer.lines.shift().msgid);
      buffer.complete = false;
      buffer.oldest = '';
    }
    this.count(buffer, line);
    if (TEXTS.includes(kind) && line.highlight && !line.own && !line.hidden && !this.isMuted(buffer)) this.onAlert(buffer, line);
    return line;
  }

  line(kind, text, { from = '', time = new Date(), highlight = false, msgid = '', hidden = false, replyTo = '', spans } = {}) {
    const formatted = spans ? { text, spans } : read(text);
    return {
      id: ++this.lineId, kind, text: formatted.text, from: clean(from), time, highlight, msgid, hidden, replyTo,
      own: same(from, this.nick),
      /** Formatting. See `read`. */
      spans: TEXTS.includes(kind) ? formatted.spans : [],
      /** ID of the last change, if there was one. */
      edited: 0,
      deleted: false,
    };
  }

  count(buffer, line) {
    const { kind, own, highlight, hidden } = line;
    if (!TEXTS.includes(kind) || own || hidden) return;
    const watched = buffer === this.active && this.watching();
    // Those that were missed may arrive after newer ones.
    if (!watched && (!buffer.unread || line.time < buffer.firstNew?.time)) buffer.firstNew = line;
    buffer.unread += 1;
    buffer.highlight ||= highlight && !this.isMuted(buffer);
  }

  // --- What to be alerted to

  isMuted(buffer) {
    return this.muted.has(lower(buffer.name));
  }

  mute(name, wanted) {
    if (!name && this.active === this.server) {
      const names = [...this.muted.values()].join(' ');
      return this.info(names ? `Muted: ${names}` : 'No conversation is muted');
    }
    const title = name || this.active.name;
    if (this.muted.has(lower(title)) === wanted) throw new Error(`${title} is ${wanted ? 'already' : 'not'} muted`);
    if (wanted) this.muted.set(lower(title), title);
    else this.muted.delete(lower(title));
    const buffer = this.find(title);
    if (wanted && buffer) buffer.highlight = false;
    this.info(wanted ? `Nothing in ${title} alerts you any more. /unmute ${title} to undo this`
      : `You are alerted to ${title} again`);
  }

  changeAlerts(words, wanted) {
    if (!words) {
      const all = [...this.alerts.values()].join(', ');
      return this.info(all ? `You are alerted to: ${all}` : 'You are alerted to your name only');
    }
    const key = words.toLowerCase();
    if (this.alerts.has(key) === wanted) throw new Error(`'${words}' is ${wanted ? 'already' : 'not'} on the list`);
    if (wanted) this.alerts.set(key, words);
    else this.alerts.delete(key);
    this.info(wanted ? `You will be alerted to '${words}'` : `You are no longer alerted to '${words}'`);
  }

  // --- Who comes and goes

  /** Adds (+) or removes (-) names on the server. */
  monitor(action, names) {
    // As many as certainly fit a line.
    for (let i = 0; this.canMonitor && i < names.length; i += 10) {
      this.send('MONITOR', action, names.slice(i, i + 10).join(','));
    }
  }

  onMonitored(names, online) {
    for (const name of names.split(',')) {
      const [nick] = name.split('!');
      const known = this.monitored.get(lower(nick));
      if (!known || known.online === online) continue;
      // That someone is not there yet is no news.
      if (online || known.online !== null) this.info(`${nick} is ${online ? 'online' : 'offline'}`);
      known.online = online;
    }
  }

  changeMonitored(nick, wanted) {
    if (!nick) {
      const names = [...this.monitored.values()].map((m) => m.nick + (m.online ? ' (online)' : ''));
      return this.info(names.length ? `You are told about ${names.join(', ')}` : 'You are not told about anyone');
    }
    if (/[,\s!@]/.test(nick)) throw new Error(`'${nick}' is not a valid nickname`);
    if (!this.canMonitor) throw new Error('This server does not offer that');
    const key = lower(nick);
    if (this.monitored.has(key) === wanted) throw new Error(`${nick} is ${wanted ? 'already' : 'not'} on the list`);
    if (wanted) this.monitored.set(key, { nick, online: null });
    else this.monitored.delete(key);
    this.info(wanted ? `You will be told when ${nick} comes and goes` : `You are no longer told about ${nick}`);
    this.monitor(wanted ? '+' : '-', [nick]);
  }

  // --- Ignoring people

  ignores(nick) {
    return !same(nick, this.nick) && (this.ignored.has(lower(nick)) || this.aliases.has(lower(nick)));
  }

  ignore(nick, hide) {
    const key = lower(nick);
    if (hide && same(nick, this.nick)) throw new Error('You cannot ignore yourself');
    if (hide) this.ignored.set(key, nick);
    else if (this.ignores(nick)) {
      this.ignored.delete(this.aliases.get(key) ?? key);
      this.aliases.delete(key);
    } else throw new Error(`${nick} is not ignored`);
    for (const buffer of this.buffers) {
      for (const line of buffer.lines) {
        if (TEXTS.includes(line.kind) && same(line.from, nick)) line.hidden = hide;
      }
      buffer.revision += 1;
    }
    this.info(hide ? `You no longer see what ${nick} writes. /unignore ${nick} to undo this`
      : `You see what ${nick} writes again`);
  }

  /**
   * Once we cannot see them any more, anyone might take the other name of
   * someone ignored.
   */
  forgetAlias(nick) {
    if (!this.buffers.some((b) => b.members.has(lower(nick)))) this.aliases.delete(lower(nick));
  }

  // --- Earlier messages

  /** Whether the server keeps messages of this channel for us. */
  hasHistory(buffer) {
    return (buffer.joined || (buffer.kind === 'query' && this.registered))
      && this.account !== null && this.caps.has('draft/chathistory');
  }

  loadOlder(buffer) {
    if (!this.hasHistory(buffer) || buffer.loading || buffer.complete) return;
    const oldest = buffer.oldest || buffer.lines.find((line) => line.msgid)?.msgid;
    if (oldest) this.load(buffer, 'older', 'BEFORE', `msgid=${oldest}`, PAGE);
    else this.load(buffer, 'older', 'LATEST', '*', PAGE);
  }

  /** Finds out about private conversations since the last message we have. */
  loadConversations() {
    if (this.account === null || !this.caps.has('draft/chathistory')) return;
    // Noted now, as new messages may arrive before the answer.
    const queries = this.buffers.filter((b) => b.kind === 'query');
    for (const b of queries) b.anchor = b.lines.findLast((line) => line.msgid);
    const newest = Math.max(0, ...queries.map((b) => b.anchor?.time.getTime() ?? 0));
    const at = (time) => `timestamp=${new Date(time).toISOString()}`;
    // The other end is later than any message, whatever our clock says.
    this.send('CHATHISTORY', 'TARGETS', at(newest), 'timestamp=2100-01-01T00:00:00.000Z', String(PAGE));
  }

  /** After joining: what was missed since the last message we have, if any. */
  loadRecent(buffer) {
    if (!this.hasHistory(buffer)) return;
    const newest = buffer.kind === 'query' ? buffer.anchor : buffer.lines.findLast((line) => line.msgid);
    if (newest) this.load(buffer, 'missed', 'AFTER', `msgid=${newest.msgid}`, PAGE);
    else this.load(buffer, 'latest', 'LATEST', '*', FIRST_PAGE);
  }

  load(buffer, what, subcommand, from, limit) {
    buffer.loading = what;
    this.send('CHATHISTORY', subcommand, buffer.name, from, String(limit));
  }

  said(message) {
    const { tags, command, params: [, text = ''] } = message;
    const batch = this.batches.get(tags.get('batch'));
    if (!batch?.opening) return this.edits(message) ? this.tagged(message) : this.text(message);
    // A line of a message, which is complete at the end of the batch.
    const between = batch.text === null || tags.has('draft/multiline-concat') ? '' : '\n';
    batch.text = (batch.text ?? '') + between + text;
    batch.command = command;
  }

  batch(message) {
    const { params: [name, type, target], tags } = message;
    if (name.startsWith('+') && type === 'draft/multiline') {
      this.batches.set(name.slice(1), { opening: message, command: 'PRIVMSG', text: null });
      return;
    }
    if (name.startsWith('+') && type === 'chathistory') {
      const end = tags.has('draft/chathistory-end');
      this.batches.set(name.slice(1), { buffer: this.find(target), messages: [], end });
      return;
    }
    if (name.startsWith('+') && type === 'soju.im/search') {
      this.batches.set(name.slice(1), { search: this.searches.shift(), messages: [] });
      return;
    }
    const { buffer, search, messages, end, opening, command, text } = this.batches.get(name.slice(1)) ?? {};
    this.batches.delete(name.slice(1));
    if (text) this.said({ ...opening, command, params: [opening.params[2], text] });
    if (search) {
      for (const message of messages) this.found(search, message);
      this.endSearch(search);
    }
    if (name.startsWith('-') && buffer) this.insert(buffer, messages, end);
  }

  insert(buffer, messages, end) {
    const what = buffer.loading;
    buffer.loading = null;
    const changes = [];
    const isChange = (message) => message.command !== 'PRIVMSG' && message.command !== 'NOTICE'
      || this.edits(message);
    for (const message of messages) {
      if (message.command === 'TAGMSG') this.react(buffer, message);
      else if (isChange(message)) changes.push(message);
    }
    if (what !== 'missed' && messages.length) buffer.oldest = messages[0].tags.get('msgid') ?? '';
    const lines = messages
      .filter((message) => !isChange(message) && !buffer.ids.has(message.tags.get('msgid')))
      .map((message) => this.messageLine(buffer, message));
    for (const line of lines) {
      buffer.ids.add(line.msgid);
      // For conversations, the server knows whether another device has them.
      if (buffer.kind === 'query' ? line.missed : what === 'missed') this.count(buffer, line);
    }
    // If the line about joining is gone, so is everything before it.
    const before = buffer.kind === 'query'
      ? buffer.lines.indexOf(buffer.anchor) + 1 : buffer.lines.indexOf(buffer.joinLine);
    const at = what === 'older' ? 0 : Math.max(0, before);
    buffer.lines.splice(at, 0, ...lines);
    if (what === 'missed' && lines.length) buffer.anchor = lines.at(-1);
    for (const message of changes) this.change(buffer, message);
    if (lines.length) buffer.revision += 1;
    const done = end || !messages.length;
    if (what !== 'missed') buffer.complete = done;
    else if (!done) {
      this.load(buffer, 'missed', 'AFTER', `msgid=${messages.at(-1).tags.get('msgid')}`, PAGE);
    }
    // Nothing is left of what someone wrote.
    if (done && buffer.kind === 'query' && !buffer.lines.length && buffer !== this.active) this.close(buffer);
  }

  // --- Searching

  /** Looks in a conversation, or everywhere: at what is here, and on the server. */
  startSearch(input, buffer = null) {
    const names = [];
    const words = input.split(/\s+/).filter((word) => {
      const [, nick] = /^from:(.+)/i.exec(word) ?? [];
      if (nick) names.push(nick);
      return word && !nick;
    });
    const [from = ''] = names;
    if (!words.length && !from) throw new Error('Enter what to search for');
    const search = { input, buffer, results: new Map(), waiting: false, problem: '', revision: 0 };
    this.search = search;
    const wanted = words.map((word) => word.toLowerCase());
    for (const b of buffer ? [buffer] : this.buffers) {
      for (const line of b.lines) {
        if (!TEXTS.includes(line.kind) || line.hidden || line.deleted || (from && !same(line.from, from))) continue;
        const text = line.text.toLowerCase();
        if (wanted.every((word) => text.includes(word))) {
          search.results.set(line.msgid || `line ${line.id}`, { name: b.name, line });
        }
      }
    }
    const kept = !buffer || buffer.joined || buffer.kind === 'query';
    if (!this.registered || this.account === null || !this.caps.has('soju.im/search') || !kept) return;
    search.waiting = true;
    this.searches.push(search);
    this.send('SEARCH', joinTags({
      in: buffer?.name, from, text: words.join(' '), limit: String(MAX_FOUND),
    }));
  }

  found(search, message) {
    const { tags, from, params: [target] } = message;
    const id = tags.get('msgid');
    if (search.results.has(id) || this.ignores(from)) return;
    const name = isChannel(target) || same(from, this.nick) ? target : from;
    const buffer = this.find(name) ?? new Buffer(name, isChannel(name) ? 'channel' : 'query');
    const line = this.messageLine(buffer, message);
    // Deleted here means deleted, even if the answer is older.
    if (buffer.lines.some((l) => l.msgid === id && l.deleted)) return;
    search.results.set(id, { name: clean(name), line });
  }

  endSearch(search, problem = '') {
    Object.assign(search, { waiting: false, problem, revision: search.revision + 1 });
  }

  /** What was found, the latest first. */
  get results() {
    return [...this.search?.results.values() ?? []]
      .sort((a, b) => b.line.time - a.line.time || b.line.id - a.line.id).slice(0, MAX_FOUND);
  }

  // --- Replies and reactions

  /** Whether the message in a line can be answered. */
  canAnswer(buffer, line) {
    return Boolean(line?.msgid) && !line.hidden && !line.deleted && this.registered && this.caps.has('message-tags')
      && (buffer.joined || buffer.kind === 'query');
  }

  // --- Editing and deleting

  canEdit(buffer, line) {
    return this.canAnswer(buffer, line) && line.own && line.kind !== 'notice' && this.caps.has('relayirc/edit');
  }

  canDelete(buffer, line) {
    if (!this.canAnswer(buffer, line) || !this.caps.has('draft/message-redaction')) return false;
    const status = buffer.members.get(lower(this.nick))?.status ?? '';
    return line.own || status.includes('@');
  }

  delete(buffer, line) {
    if (this.canDelete(buffer, line)) this.send('REDACT', buffer.name, line.msgid);
  }

  /** The ID of the message that another one is a new text for, if a server says so that checks it. */
  edits({ tags }) {
    return (this.caps.has('relayirc/edit') && tags.get('+draft/edit')) || '';
  }

  /** Applies a new text or a deletion to the message, if that is here. */
  change(buffer, message) {
    const { command, from, tags, params: [, id, reason = ''] } = message;
    const deleted = command === 'REDACT';
    const msgid = deleted ? id : this.edits(message);
    const line = msgid && buffer.lines.find((l) => l.msgid === msgid);
    if (!line || line.deleted) return;
    if (deleted) {
      const by = same(from, line.from) ? '' : ` by ${clean(from)}`;
      Object.assign(line, { deleted: true, text: `Deleted${by}${reason && `: ${clean(reason)}`}`, highlight: false, replyTo: '', spans: [] });
      buffer.reactions.delete(msgid);
      if (buffer.replying === line) buffer.replying = null;
      if (buffer.editing === line) buffer.editing = null;
    } else {
      // Stored ones may arrive after newer ones.
      const edited = Number(tags.get('msgid'));
      if (line.edited >= edited) return;
      const { kind, text, spans, highlight } = this.messageLine(buffer, message);
      Object.assign(line, { kind, text, spans, highlight, edited });
    }
    buffer.revision += 1;
  }

  /** The latest message of someone, or else of anyone but us. */
  latest(buffer, nick) {
    return buffer.lines.findLast((line) => this.canAnswer(buffer, line)
      && (nick ? same(line.from, nick) : !line.own));
  }

  /** The line that another one answers, if it is here. */
  answered(buffer, line) {
    return line.replyTo ? buffer.lines.find(({ msgid }) => msgid === line.replyTo) : undefined;
  }

  react(buffer, { from, tags }) {
    const target = repliesTo(tags);
    const on = tags.has('+draft/react');
    const emoji = [...clean(tags.get(on ? '+draft/react' : '+draft/unreact') ?? '')].slice(0, 16).join('');
    if (!target || !emoji) return;
    const { reactions } = buffer;
    if (!reactions.has(target)) {
      if (reactions.size >= MAX_LINES) reactions.delete(reactions.keys().next().value);
      reactions.set(target, new Map());
    }
    const all = reactions.get(target);
    if (!all.has(emoji)) {
      if (all.size >= MAX_EMOJI) return;
      all.set(emoji, new Map());
    }
    // Stored ones may arrive after newer ones.
    const id = Number(tags.get('msgid'));
    const known = all.get(emoji).get(lower(from));
    if (known && known.id > id) return;
    all.get(emoji).set(lower(from), { nick: clean(from), on, id });
    buffer.reacted.add(target);
  }

  /** What is shown below a line: each emoji, who chose it, and whether we did. */
  reactionsTo(buffer, line) {
    return [...buffer.reactions.get(line.msgid) ?? []].map(([emoji, people]) => {
      const shown = [...people.values()].filter(({ nick, on }) => on && !this.ignores(nick));
      return { emoji, nicks: shown.map(({ nick }) => nick), own: shown.some(({ nick }) => same(nick, this.nick)) };
    }).filter(({ nicks }) => nicks.length);
  }

  toggleReaction(buffer, line, emoji) {
    if (!this.canAnswer(buffer, line)) return;
    const own = this.reactionsTo(buffer, line).some((r) => r.own && r.emoji === emoji);
    const tags = { '+reply': line.msgid, [own ? '+draft/unreact' : '+draft/react']: emoji };
    this.transmit(withTags(tags, build('TAGMSG', buffer.name)));
  }

  /** A message without text of its own. Never opens a conversation. */
  tagged(message) {
    const { command, tags, from, params: [target] } = message;
    const batch = this.batches.get(tags.get('batch'));
    if (batch) return batch.messages.push(message);
    const buffer = this.find(isChannel(target) || same(from, this.nick) ? target : from);
    if (!buffer) return;
    if (command !== 'TAGMSG') {
      buffer.typing.delete(lower(from));
      return this.change(buffer, message);
    }
    this.react(buffer, message);
    const typing = tags.get('+typing');
    if (!typing || same(from, this.nick)) return;
    if (typing === 'active') buffer.typing.set(lower(from), { nick: clean(from), until: Date.now() + 2 * TYPING_EVERY });
    else buffer.typing.delete(lower(from));
  }

  // --- Typing

  /** Who is typing now. */
  whoTypes(buffer) {
    for (const [key, { until }] of buffer.typing) if (until <= Date.now()) buffer.typing.delete(key);
    return [...buffer.typing.values()].map(({ nick }) => nick).filter((nick) => !this.ignores(nick));
  }

  /** To be called when the user changes the message to be sent. */
  typing(buffer, text) {
    if (!this.registered || !this.caps.has('message-tags')) return;
    if (!buffer.joined && buffer.kind !== 'query') return;
    // Commands are nobody's business.
    const active = this.tellTyping && text.trim() !== '' && !/^\/[^/ ]/.test(text);
    if (active ? Date.now() - buffer.toldTyping < TYPING_EVERY : !buffer.toldTyping) return;
    buffer.toldTyping = active ? Date.now() : 0;
    this.transmit(withTags({ '+typing': active ? 'active' : 'done' }, build('TAGMSG', buffer.name)));
  }

  /** `presence`: who came, went or changed names, for `summary`. */
  event(buffer, text, presence = null) { return Object.assign(this.add(buffer, 'event', text), { presence }); }
  info(text, buffer = this.active) { this.add(buffer, 'info', text); }
  error(text, buffer = this.active) { this.add(buffer, 'error', text); }

  members(buffer) {
    const rank = (m) => {
      const at = this.status.findIndex(([, symbol]) => m.status.includes(symbol));
      return at < 0 ? this.status.length : at;
    };
    return [...buffer.members]
      .sort(([a, x], [b, y]) => rank(x) - rank(y) || (a < b ? -1 : 1))
      .map(([key, member]) => ({ ...member, absent: this.absent.has(key) }));
  }

  wantChannel(name, wanted) {
    this.channels = this.channels.filter((c) => !same(c, name));
    if (wanted) this.channels.push(name);
  }

  join(name, key = this.keys.get(lower(name))) {
    this.send('JOIN', name, ...(key ? [key] : []));
  }

  /** Joins the channels we want, except those that our other devices have left. */
  joinChannels() {
    const restored = this.buffers.filter((b) => b.joined);
    for (const name of this.channels.filter((c) => !this.find(c)?.joined)) {
      if (this.returning && restored.length) {
        this.wantChannel(name, false);
        this.rejoining.delete(lower(name));
        const buffer = this.find(name);
        if (buffer) this.event(buffer, 'You left this channel on another device');
      } else {
        this.join(name);
      }
    }
    if (!this.returning && restored.length && this.active === this.server) this.show(restored[0]);
    this.returning = true;
  }

  // --- From the server

  receive(line) {
    const message = parse(line);
    const { command, from, params } = message;
    const arg = (i) => params[i] ?? '';
    if (/^\d{3}$/.test(command)) return this.numeric(Number(command), params);
    const isMe = same(from, this.nick);
    const key = lower(from);
    const channel = this.find(arg(0));
    switch (command) {
      case 'PING': return this.send('PONG', arg(0));
      case 'PONG': case 'ACCOUNT': return;
      case 'TAGMSG': case 'REDACT': return this.tagged(message);
      case 'CAP': return this.capability(params);
      case 'AUTHENTICATE': return this.authenticate();
      case 'PRIVMSG': case 'NOTICE': return this.said(message);
      case 'BATCH': return this.batch(message);
      case 'PREVIEW': return this.previewed(arg(1), arg(2));
      case 'UPLOAD': return this.permits.shift()?.resolve(arg(0));
      case 'JOIN': {
        const buffer = isMe ? this.open(arg(0)) : channel;
        if (!buffer) return;
        if (isMe) {
          buffer.joined = true;
          buffer.members.clear();
          this.wantChannel(arg(0), true);
          const unasked = this.starting && !this.starting.has(lower(arg(0)));
          if (!this.rejoining.delete(lower(arg(0))) && !unasked) this.show(buffer);
          if (this.caps.has('away-notify')) {
            this.askedWho.add(lower(arg(0)));
            this.send('WHO', arg(0));
          }
        }
        // If they are away, the server says so next.
        this.absent.delete(key);
        buffer.members.set(key, { nick: clean(from), status: '' });
        const named = arg(1) && arg(1) !== '*' && !same(arg(1), from);
        const account = named ? `logged in as ${arg(1)}` : '';
        const line = this.event(buffer, `${from} joined${inBrackets(account)}`, isMe ? null : { kind: 'join', nick: clean(from) });
        if (isMe) {
          buffer.joinLine = line;
          this.loadRecent(buffer);
        }
        return;
      }
      case 'PART':
        if (!channel) return;
        if (isMe) {
          this.wantChannel(arg(0), false);
          return this.close(channel);
        }
        channel.members.delete(key);
        this.forgetAlias(from);
        return this.event(channel, `${from} left${inBrackets(arg(1))}`, { kind: 'leave', nick: clean(from) });
      case 'KICK':
        if (!channel) return;
        if (same(arg(1), this.nick)) {
          channel.joined = false;
          channel.members.clear();
          this.wantChannel(arg(0), false);
          return this.error(`You were kicked by ${from}${inBrackets(arg(2))}. /join ${arg(0)} to return`, channel);
        }
        channel.members.delete(lower(arg(1)));
        this.forgetAlias(arg(1));
        return this.event(channel, `${arg(1)} was kicked by ${from}${inBrackets(arg(2))}`);
      case 'QUIT':
        this.absent.delete(key);
        for (const buffer of this.buffers) {
          if (buffer.members.delete(key)) {
            this.event(buffer, `${from} quit${inBrackets(arg(0))}`, { kind: 'leave', nick: clean(from) });
          }
        }
        this.forgetAlias(from);
        // Our old session has finally timed out.
        if (same(from, this.wantedNick) && !isMe) this.send('NICK', this.wantedNick);
        return;
      case 'NICK': return this.renamed(from, arg(0), isMe);
      case 'AWAY': return this.setAbsent(from, arg(0) !== '');
      case 'TOPIC':
        if (!channel) return;
        channel.topic = clean(arg(1));
        return this.event(channel, arg(1)
          ? `${from} changed the topic to: ${arg(1)}` : `${from} cleared the topic`);
      case 'MODE':
        if (!channel) return this.event(this.server, `Your mode is now ${params.slice(1).join(' ')}`);
        this.modes(channel, params.slice(1));
        return this.event(channel, `${from} set mode ${params.slice(1).join(' ')}`);
      case 'INVITE':
        if (this.ignores(from)) return;
        if (!same(arg(0), this.nick)) return this.event(this.find(arg(1)) ?? this.server, `${from} invited ${arg(0)}`);
        return this.info(`${from} invited you to ${arg(1)}. /join ${arg(1)} to accept`);
      case 'REGISTER': case 'PASSWD':
        if (arg(0) === 'CONTINUE') {
          // That was the current password.
          this.newPassword = null;
          return this.info('Now enter /passwd with your new password');
        }
        if (arg(0) !== 'SUCCESS') return;
        // From now on, log in when reconnecting.
        if (this.newPassword) {
          this.login = { account: this.account ?? arg(1), password: this.newPassword };
          if (command === 'REGISTER') this.login.account = arg(1);
        }
        this.newPassword = null;
        return this.info(command === 'PASSWD' ? 'Password changed'
          : `Account ${arg(1)} created. Enter its password when you connect next time`);
      case 'CHATHISTORY':
        if (arg(0) === 'TARGETS' && !isChannel(arg(1)) && (this.find(arg(1)) || !this.ignores(arg(1)))) this.loadRecent(this.open(arg(1)));
        return;
      case 'SETNAME': return isMe ? this.info(`Your real name is now ${arg(0)}`) : undefined;
      case 'NOTE': return this.info(params.at(-1) ?? '');
      case 'FAIL':
        if (arg(0) === 'CHATHISTORY') {
          const buffer = this.find(arg(3));
          if (buffer) Object.assign(buffer, { loading: null, complete: true });
          return;
        }
        if (arg(0) === 'SEARCH') {
          const search = this.searches.shift();
          if (search) this.endSearch(search, params.at(-1));
          return;
        }
        if (arg(0) === 'PREVIEW') return this.previewed('END');
        if (arg(0) === 'UPLOAD') return this.permits.shift()?.reject(new Error(params.at(-1)));
        if (arg(0) !== 'REDACT' && arg(0) !== 'PRIVMSG') this.newPassword = null;
        return this.error(params.at(-1) ?? '');
      case 'ERROR':
        // Coming back would replace the other session in turn, without end, or
        // undo what a moderator has decided.
        if (/^(Replaced by|Password changed|Killed by|Banned|Bad password|Too many failed)/.test(arg(0))) {
          this.refused ??= arg(0);
        }
        return this.error(arg(0), this.server);
      default:
        return this.info([command, ...params].join(' '), this.server);
    }
  }

  capability(params) {
    const [, verb = '', ...rest] = params;
    const items = (rest.at(-1) ?? '').split(' ').filter(Boolean);
    const names = items.map((c) => c.split('=')[0]);
    const limits = items.find((c) => c.startsWith('draft/multiline='));
    if (limits) {
      const limit = (name) => Number(new RegExp(`\\b${name}=(\\d+)`).exec(limits)?.[1] ?? Infinity);
      this.limits = { bytes: limit('max-bytes'), lines: limit('max-lines') };
    }
    switch (verb.toUpperCase()) {
      case 'LS': {
        for (const name of names) this.offered.add(name);
        if (rest.length > 1) return; // more lines follow
        if (this.login && !this.offered.has('sasl')) {
          this.refused = 'The server does not offer logins on this connection';
          return;
        }
        const wanted = [...WANTED_CAPS, ...(this.login ? ['sasl'] : [])]
          .filter((c) => this.offered.has(c));
        if (wanted.length) this.send('CAP', 'REQ', wanted.join(' '));
        else this.register();
        return;
      }
      case 'ACK':
        for (const name of names) this.caps.add(name);
        if (['draft/multiline', 'batch', 'message-tags'].every((name) => this.caps.has(name))) this.multiline = this.limits;
        if (names.includes('sasl')) this.send('AUTHENTICATE', 'PLAIN');
        else this.register();
        return;
      case 'NAK': this.register();
    }
  }

  authenticate() {
    if (!this.login) return;
    const { account, password } = this.login;
    const bytes = new TextEncoder().encode(`\0${account}\0${password}`);
    const data = btoa(String.fromCodePoint(...bytes));
    // Sent in pieces of 400. The first shorter one, if need be empty, ends it.
    for (let at = 0; at <= data.length; at += 400) {
      this.send('AUTHENTICATE', data.slice(at, at + 400) || '+');
    }
  }

  text(message) {
    const { tags, from, isUser, command, params: [target, text] } = message;
    if (text === undefined) return;
    const batch = this.batches.get(tags.get('batch'));
    if (batch) {
      batch.messages.push(message);
      return;
    }
    const notice = command === 'NOTICE';
    const own = same(from, this.nick);
    let buffer;
    if (isChannel(target)) buffer = this.open(target);
    else if (notice && !isUser) buffer = this.server;
    else if (own) buffer = this.open(target);
    else if (this.ignores(from)) buffer = this.find(from);
    else if (notice) buffer = this.find(from) ?? this.active;
    else buffer = this.open(from);

    // Someone ignored does not get to open a conversation.
    if (!buffer || buffer.ids.has(tags.get('msgid'))) return;
    buffer.typing.delete(lower(from));
    const line = this.messageLine(buffer, message);
    this.add(buffer, line.kind, line.text, line);
  }

  /** Whether a text has our name in it, or a word that we look out for. */
  concerns(text) {
    const plain = clean(text);
    return mentions(plain, this.nick) || [...this.alerts.values()].some((words) => contains(plain, words));
  }

  messageLine(buffer, { tags, from, isUser, command, params: [, text] }) {
    const notice = command === 'NOTICE';
    const action = text.startsWith(ACTION);
    const shown = action ? trimEnd(text.slice(ACTION.length), '\x01') : text;
    const stamp = new Date(tags.get('time') ?? Number.NaN);
    const kind = notice ? 'notice' : 'message';
    const own = same(from, this.nick);
    const replyTo = repliesTo(tags);
    const toUs = this.answered(buffer, { replyTo })?.own;
    const line = this.line(action ? 'action' : kind, shown, {
      from: from || 'server',
      time: Number.isNaN(stamp.getTime()) ? new Date() : stamp,
      highlight: !own && !notice && (buffer.kind === 'query' || toUs || this.concerns(shown)),
      msgid: tags.get('msgid') ?? '',
      hidden: isUser && this.ignores(from),
      replyTo,
    });
    line.missed = tags.has('relayirc/missed');
    line.edited = Number(tags.get('relayirc/edited') ?? 0);
    return line;
  }

  renamed(from, to, isMe) {
    const text = isMe ? `You are now known as ${to}` : `${from} is now known as ${to}`;
    if (isMe) {
      this.nick = to;
      this.wantedNick = to;
      this.event(this.server, text);
    }
    if (!isMe && this.ignores(from)) {
      const name = this.aliases.get(lower(from)) ?? lower(from);
      this.aliases.delete(lower(from));
      if (!this.ignored.has(lower(to))) this.aliases.set(lower(to), name);
    }
    if (this.absent.delete(lower(from))) this.absent.add(lower(to));
    for (const buffer of this.buffers.slice(1)) {
      const member = buffer.members.get(lower(from));
      const conversation = buffer.kind === 'query' && same(buffer.name, from);
      if (member) {
        buffer.members.delete(lower(from));
        buffer.members.set(lower(to), { ...member, nick: clean(to) });
      }
      if (conversation) {
        if (this.muted.delete(lower(from))) this.muted.set(lower(to), clean(to));
        buffer.name = clean(to);
      }
      for (const [id, all] of buffer.reactions) {
        for (const people of all.values()) {
          const reaction = people.get(lower(from));
          if (!reaction) continue;
          people.delete(lower(from));
          people.set(lower(to), { ...reaction, nick: clean(to) });
          buffer.reacted.add(id);
        }
      }
      if (member || conversation) {
        this.event(buffer, text, isMe ? null : { kind: 'rename', nick: clean(from), to: clean(to) });
      }
    }
  }

  setAbsent(nick, absent) {
    if (absent) {
      this.absent.add(lower(nick));
    } else {
      this.absent.delete(lower(nick));
      const buffer = this.find(nick);
      if (buffer) buffer.awayShown = '';
    }
  }

  /** Tracks operator and voice changes in the member list, and the password. */
  modes(buffer, [letters = '', ...params]) {
    let adding = true;
    for (const letter of letters) {
      if (letter === '+' || letter === '-') {
        adding = letter === '+';
        continue;
      }
      const status = this.status.find(([l]) => l === letter);
      if (!status) {
        const hasParam = this.alwaysParam.includes(letter) || (adding && this.setParam.includes(letter));
        const param = hasParam ? params.shift() : '';
        if (letter !== 'k') continue;
        if (!adding) this.keys.delete(lower(buffer.name));
        else if (param && param !== '*') this.keys.set(lower(buffer.name), param);
        continue;
      }
      const member = buffer.members.get(lower(params.shift() ?? ''));
      if (!member) continue;
      const held = this.status.map(([, symbol]) => symbol)
        .filter((symbol) => (symbol === status[1] ? adding : member.status.includes(symbol)));
      member.status = held.join('');
    }
  }

  learn(token) {
    const [name, value = ''] = token.split('=');
    if (name === 'PREFIX') {
      const match = /^\((\w+)\)(\S+)$/.exec(value);
      if (match) this.status = [...match[1]].map((letter, i) => [letter, match[2][i]]);
    } else if (name === 'CHANMODES') {
      const [lists = '', always = '', set = ''] = value.split(',');
      this.alwaysParam = lists + always;
      this.setParam = set;
    } else if (name === 'relayirc/PREVIEWS') {
      this.hasPreviews = true;
    } else if (name === 'relayirc/IMAGES') {
      this.imageSize = Number(value) || 0;
    } else if (name === 'MONITOR') {
      this.canMonitor = true;
    } else if (name === 'NETWORK') {
      this.server.name = clean(value) || this.server.name;
    }
  }

  numeric(code, params) {
    const arg = (i) => params[i] ?? '';
    const rest = params.slice(1).join(' ');
    const channel = this.find(arg(1));
    switch (code) {
      case 1: {
        this.registered = true;
        this.everRegistered = true;
        // Not what we asked for: it is the name our other devices use.
        if (!same(this.nick, arg(0))) this.wantedNick = arg(0);
        this.nick = arg(0);
        this.info(arg(1), this.server);
        // Owning the nickname, we need not wait for it to be free.
        if (!same(this.nick, this.wantedNick) && this.account && same(this.account, this.wantedNick)) {
          this.send('NICK', this.wantedNick);
        }
        if (this.away !== null) this.send('AWAY', this.away);
        if (this.account) this.starting = new Set(this.channels.map(lower));
        else this.joinChannels();
        return;
      }
      case 324:
        if (channel) this.modes(channel, params.slice(2));
        return this.info(rest);
      case 475:
        this.keys.delete(lower(arg(1)));
        return this.error(`${arg(1)} needs the right password: /join ${arg(1)} <password>`, channel ?? this.active);
      case 5: return params.slice(1).forEach((token) => this.learn(token));
      case 301:
        if (!this.inWhois) {
          // Once is enough for each reason.
          this.absent.add(lower(arg(1)));
          if (channel?.awayShown === arg(2)) return;
          if (channel) channel.awayShown = arg(2);
        }
        return this.event(channel && !this.inWhois ? channel : this.active, `${arg(1)} is away: ${arg(2)}`);
      case 311:
        this.inWhois = true;
        return this.info(`${arg(1)} is ${arg(2)}@${arg(3)} (${arg(5)})`);
      case 317: return this.info(`${arg(1)} has been idle for ${arg(2)} seconds`);
      case 346: case 348: case 367: {
        this.masks += 1;
        const [by] = arg(3).split('!');
        const what = { 346: 'may join uninvited', 348: 'is exempt from bans', 367: 'is banned' }[code];
        return this.info(`${arg(2)} ${what}${inBrackets(by && `set by ${by}`)}`, channel);
      }
      case 347: case 349: case 368:
        if (!this.masks) this.info(`This list of ${arg(1)} is empty`, channel);
        this.masks = 0;
        return;
      case 318: this.inWhois = false; return;
      case 319: return this.info(`${arg(1)} is in ${arg(2)}`);
      case 315: this.askedWho.delete(lower(arg(1))); return;
      case 352:
        if (this.askedWho.has(lower(arg(1)))) return this.setAbsent(arg(5), arg(6).startsWith('G'));
        return this.info(rest);
      case 322: return this.info(`${arg(1)} (${arg(2)} users) ${arg(3)}`);
      case 330: return this.info(`${arg(1)} is logged in as ${arg(2)}`);
      case 331:
        if (channel) channel.topic = '';
        return this.info(rest);
      case 332:
        if (channel) channel.topic = clean(arg(2));
        return this.event(channel ?? this.active, `Topic: ${arg(2)}`);
      case 353: {
        const buffer = this.find(arg(2));
        if (!buffer) return;
        if (buffer.namesComplete) buffer.members.clear();
        buffer.namesComplete = false;
        const symbols = this.status.map(([, symbol]) => symbol);
        for (const name of arg(3).split(' ').filter(Boolean)) {
          let at = 0;
          while (symbols.includes(name[at])) at += 1;
          const nick = name.slice(at);
          buffer.members.set(lower(nick), { nick: clean(nick), status: name.slice(0, at) });
        }
        return;
      }
      case 366:
        if (channel) channel.namesComplete = true;
        return;
      case 219: case 321: case 323: case 329: case 333: case 911: return;
      case 376: case 422:
        if (this.starting) this.joinChannels();
        this.starting = null;
        this.loadConversations();
        this.monitor('+', [...this.monitored.values()].map(({ nick }) => nick));
        return;
      case 730: case 731: return this.onMonitored(arg(1), code === 730);
      case 900:
        this.account = arg(2);
        return this.info(arg(3), this.server);
      case 903: return this.register();
      case 904: case 905: case 906:
        this.refused = 'Wrong nickname or password';
        return;
      case 432:
        if (this.registered) break;
        this.refused = 'This nickname is not allowed. Use letters, digits and -_[]{}|^, and begin with a letter';
        return;
      case 433:
        if (this.registered) break;
        this.nick = `${arg(1).slice(0, 25)}_`;
        if (this.nick.length <= arg(1).length) {
          this.refused = 'This nickname is in use';
          return;
        }
        this.info(`${arg(1)} is in use, trying ${this.nick}`, this.server);
        return this.send('NICK', this.nick);
      case 464: this.refused = 'Wrong server password'; return;
      case 465: this.refused ??= arg(1); return;
    }
    if (code >= 400 && code < 600) {
      const named = params.slice(1).map((p) => this.find(p)).find(Boolean);
      return this.error(rest, named);
    }
    const banner = code < 100 || (code >= 250 && code < 270) || code === 372 || code === 375;
    this.info(rest, banner ? this.server : this.active);
  }

  // --- From the user

  /** Handles a line typed in. Problems are shown in the active buffer. */
  /** False if that was not possible, which is then explained. */
  input(line) {
    try {
      if (!/^\/[^/ ]/.test(line)) {
        const text = line.replace(/^\/\//, '/');
        const { active } = this;
        if (active.editing) this.edit(active, active.editing, text);
        else this.say(active, text);
        return true;
      }
      const [name, args] = cutWord(line.slice(1));
      const texts = ['color', 'edit', 'msg', 'reply'].includes(name.toLowerCase());
      this.command(name.toLowerCase(), texts ? args : args.replaceAll('\n', ' '));
      return true;
    } catch (error) {
      this.error(error.message);
      return false;
    }
  }

  /** What others receive must fit 512 bytes, with our name and address. */
  room(buffer, action) {
    return 512 - `:${this.nick}!~web@ PRIVMSG ${buffer.name} :\r\n`.length - 63 - (action ? 9 : 0);
  }

  edit(buffer, line, text) {
    if (!this.registered) throw new Error('Not connected');
    if (!this.canEdit(buffer, line)) throw new Error('This message cannot be changed');
    const action = line.kind === 'action';
    const typed = action ? text.replaceAll('\n', ' ') : trimLines(text);
    if (typed !== marked(line)) this.post(buffer, { '+draft/edit': line.msgid }, write(typed), action);
    buffer.editing = null;
    buffer.toldTyping = 0;
  }

  /** Sends a text, with its codes, as one message. */
  post(buffer, tags, coded, action) {
    const room = this.room(buffer, action);
    const lines = coded.split('\n').flatMap((line) => chop(line, room).map((piece, i) => [piece, i > 0]));
    if (lines.length === 1) {
      const body = action ? `${ACTION}${coded}\x01` : coded;
      return this.transmit(withTags(tags, `PRIVMSG ${buffer.name} :${body}`));
    }
    if (action || !this.multiline) throw new Error('This is too long for one message');
    const most = this.multiline;
    if (lines.length > most.lines) throw new Error(`A message can have ${most.lines} lines, and this needs ${lines.length}`);
    if (new TextEncoder().encode(coded).length > most.bytes) throw new Error(`This is too long: a message can have ${most.bytes} bytes`);
    this.batchId += 1;
    const name = `m${this.batchId}`;
    this.transmit(withTags(tags, `BATCH +${name} draft/multiline ${buffer.name}`));
    for (const [piece, continues] of lines) {
      const mark = continues ? ';draft/multiline-concat' : '';
      this.transmit(`@batch=${name}${mark} PRIVMSG ${buffer.name} :${piece}`);
    }
    this.transmit(`BATCH -${name}`);
  }

  say(buffer, text, action = false, answering = buffer.replying, coded = write(text)) {
    if (buffer === this.server) throw new Error('This is not a conversation. /join a channel first');
    if (!this.registered) throw new Error('Not connected');
    if (!text.trim()) return;
    let replyTo = this.canAnswer(buffer, answering) ? answering.msgid : '';
    let messages;
    if (this.multiline && !action) {
      messages = [trimLines(coded)];
      this.post(buffer, { '+reply': replyTo }, messages[0], action);
    } else {
      messages = this.divided(buffer, action ? coded.replaceAll('\n', ' ') : coded, action);
      for (const message of messages) {
        this.post(buffer, { '+reply': replyTo }, message, action);
        replyTo = '';
      }
    }
    if (!this.caps.has('echo-message')) {
      for (const message of messages) this.add(buffer, action ? 'action' : 'message', message, { from: this.nick });
    }
    buffer.replying = null;
    buffer.firstNew = null;
    // The message itself says that we are done.
    buffer.toldTyping = 0;
  }

  /** A message for each line, and more for long ones. */
  divided(buffer, coded, action) {
    // Formatting goes on in the next piece, which takes some room.
    const codes = clean(coded) === coded ? 0 : 12;
    let carried = '';
    const lines = coded.split('\n').filter((line) => line.trim());
    return lines.flatMap((line) => split(line, this.room(buffer, action) - codes)).map((part) => {
      const piece = carried + part;
      carried = codes ? unfinished(piece) : '';
      return piece;
    });
  }

  command(name, args) {
    if (!Object.hasOwn(COMMANDS, name)) throw new Error(`Unknown command /${name}. Try /help`);
    const [first, rest] = cutWord(args);
    const here = this.active.kind === 'channel' ? this.active.name : null;
    const misuse = () => new Error(`Usage: /${name} ${COMMANDS[name][0]}`);
    // For commands with an optional leading channel.
    const scoped = () => {
      if (isChannel(first)) return [first, rest];
      if (here) return [here, args];
      throw misuse();
    };
    const need = (value) => { if (!value) throw misuse(); };
    const optional = (text) => (text ? [text] : []);

    if (name === 'help') {
      for (const [command, [usage, summary]] of Object.entries(COMMANDS)) {
        this.info(`/${command} ${usage} - ${summary}`);
      }
      return this.info('Tab completes names, Up and Down recall what you typed, Shift+Enter starts a new line');
    }
    if (name === 'ignore' && !first) {
      const names = [...this.ignored.values()].join(' ');
      return this.info(names ? `Ignored: ${names}` : 'You ignore nobody');
    }
    if (name === 'alert' || name === 'unalert') {
      if (name === 'unalert') need(args);
      return this.changeAlerts(args.trim(), name === 'alert');
    }
    if (name === 'mute' || name === 'unmute') return this.mute(first, name === 'mute');
    if (name === 'search') {
      need(first);
      return this.startSearch(args, this.active === this.server ? null : this.active);
    }
    if (name === 'typing') {
      need(first === 'on' || first === 'off');
      this.tellTyping = first === 'on';
      return this.info(this.tellTyping ? 'Others see when you are typing' : 'Others no longer see that you are typing');
    }
    if (name === 'ignore' || name === 'unignore') {
      need(first);
      return this.ignore(first, name === 'ignore');
    }
    if (name === 'part' && !isChannel(first) && this.active.kind === 'query') return this.close(this.active);
    if (name === 'part') {
      const [channel, reason] = scoped();
      const buffer = this.find(channel);
      // There is nothing to leave on the server after a kick.
      if (buffer && !buffer.joined) {
        this.wantChannel(channel, false);
        return this.close(buffer);
      }
      return this.send('PART', channel, ...optional(reason));
    }
    if (name === 'quit') {
      this.refused = 'You have left';
      if (this.registered) this.send('QUIT', ...optional(args));
      return;
    }
    if (!this.registered) throw new Error('Not connected');
    switch (name) {
      case 'away':
        this.away = args || null;
        return this.send('AWAY', ...optional(args));
      case 'color': {
        need(first && rest);
        return this.say(this.active, rest, false, this.active.replying, coloured(first, rest));
      }
      case 'delete': {
        const line = this.active.lines.findLast((l) => this.canDelete(this.active, l)
          && (first ? same(l.from, first) : l.own));
        if (!line) throw new Error('There is no message that you can delete');
        return this.delete(this.active, line);
      }
      case 'edit': {
        need(args);
        const line = this.active.lines.findLast((l) => this.canEdit(this.active, l));
        if (!line) throw new Error('There is no message that you can change');
        return this.edit(this.active, line, args);
      }
      case 'invite': {
        const channel = cutWord(rest)[0] || here;
        need(first && channel);
        return this.send('INVITE', first, channel);
      }
      case 'join': {
        need(first);
        const channel = isChannel(first) ? first : `#${first}`;
        const buffer = this.find(channel);
        if (buffer?.joined) return this.show(buffer);
        this.rejoining.delete(lower(channel));
        const [password] = cutWord(rest);
        if (password) this.keys.set(lower(channel), password);
        return this.join(channel);
      }
      case 'kick': {
        const [channel, who] = scoped();
        const [nick, reason] = cutWord(who);
        need(nick);
        return this.send('KICK', channel, nick, ...optional(reason));
      }
      case 'kill': need(first); return this.send('KILL', first, ...optional(rest));
      case 'kline': {
        if (!first) return this.send('STATS', 'k');
        const timed = /^\d+[mhd]?$/.test(first);
        const [target, reason] = cutWord(timed ? rest : args);
        need(target);
        return this.send('KLINE', ...(timed ? [first] : []), target, ...optional(reason));
      }
      case 'history': return this.send('HISTORY', ...args.split(/\s+/).filter(Boolean));
      case 'monitor': return this.changeMonitored(first, true);
      case 'unmonitor': need(first); return this.changeMonitored(first, false);
      case 'setname': need(args); return this.send('SETNAME', args);
      case 'list': return this.send('LIST');
      case 'me': need(args); return this.say(this.active, args, true);
      case 'mode': {
        const words = args.split(/\s+/).filter(Boolean);
        if (!words.length || /^[+-]/.test(first)) words.unshift(here ?? this.nick);
        return this.send('MODE', ...words);
      }
      case 'msg':
        need(first);
        if (!isChannel(first)) {
          build('PRIVMSG', first, '');
          this.show(this.open(first));
        }
        if (rest) this.say(this.open(first), rest);
        return;
      case 'nick': need(first); return this.send('NICK', first);
      case 'react': {
        need(first);
        const line = this.latest(this.active, rest);
        if (!line) throw new Error('There is no message to react to');
        return this.toggleReaction(this.active, line, first);
      }
      case 'reply': {
        need(first && rest);
        const line = this.latest(this.active, first);
        if (!line) throw new Error(`There is no message of ${first} to answer`);
        return this.say(this.active, rest, false, line);
      }
      case 'register': case 'passwd':
        need(args);
        if (!this.options.secure) throw new Error('Open this page over https first, or your password could be overheard');
        if (name === 'register' && !this.offered.has('draft/account-registration')) {
          throw new Error('This server does not offer accounts here');
        }
        if (name === 'passwd' && !this.account) throw new Error('Log in first, by entering your password when connecting');
        this.newPassword = args;
        return name === 'register' ? this.send('REGISTER', '*', '*', args) : this.send('PASSWD', args);
      case 'topic': {
        const [channel, text] = scoped();
        return this.send('TOPIC', channel, ...optional(text));
      }
      case 'unkline': need(first); return this.send('UNKLINE', first);
      case 'whois': need(first); return this.send('WHOIS', first);
    }
  }

  /** Completes the word before `cursor`. Returns the candidates, in order. */
  complete(text, cursor) {
    const start = text.lastIndexOf(' ', cursor - 1) + 1;
    const word = lower(text.slice(start, cursor));
    if (!word) return { start, options: [] };
    let names;
    if (start === 0 && word.startsWith('/')) names = Object.keys(COMMANDS).map((c) => `/${c} `);
    else if (isChannel(word)) names = this.buffers.filter((b) => b.kind === 'channel').map((b) => `${b.name} `);
    else {
      names = this.members(this.active).map((m) => m.nick).filter((n) => !same(n, this.nick));
      if (this.active.kind === 'query') names.push(this.active.name);
      names = names.map((n) => n + (start === 0 ? ': ' : ' '));
    }
    return { start, options: names.filter((n) => lower(n).startsWith(word)) };
  }
}
