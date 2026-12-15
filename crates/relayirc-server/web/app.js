// The page: shows the state kept by `Client`, and runs the connection.

import { marked, pieces, veiled } from './format.js';
import { Client, images, links, lower, summary } from './irc.js';
import { prepare } from './picture.js';

const $ = (id) => document.getElementById(id);
const STORE = 'relayirc';
/** Where images are on our server. */
const IMAGES = new URL('images/', import.meta.url).href;
const MAX_ROWS = 2000;
/** This many lines about who comes and goes become one. */
const FOLD = 3;
const MAX_FOLDED = 500;
const EMOJI = ['👍', '❤️', '😂', '🎉', '👀', '🙏'];
/** Passwords may only be typed where nobody can listen in. */
const SECURE = location.protocol === 'https:'
  || ['localhost', '127.0.0.1', '[::1]'].includes(location.hostname);

let client = null;
let socket = null;
let attempts = 0;
let retryTimer = 0;
let retryAt = 0;
let heard = 0;

// --- Connection

function connect() {
  clearTimeout(retryTimer);
  retryAt = 0;
  // Next to this file, rather than where the address bar says.
  const url = new URL('./', import.meta.url);
  url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:';
  const current = new WebSocket(url, ['text.ircv3.net']);
  socket = current;
  heard = Date.now();
  current.onopen = () => client.opened();
  current.onmessage = ({ data }) => {
    heard = Date.now();
    client.receive(data);
    if (client.registered) attempts = 0;
    // A failed login, for example. The server would wait for another try.
    if (client.refused && !client.registered) current.close();
    changed();
  };
  current.onclose = () => lost(current);
  changed();
}

function lost(which) {
  if (which !== socket) return;
  which.onopen = which.onmessage = which.onclose = null;
  which.close();
  socket = null;
  client.closed();
  if (client.refused || !client.everRegistered) {
    const reason = client.server.lines.findLast((line) => line.kind === 'error')?.text;
    const text = client.refused ?? reason
      ?? 'Could not connect. The server may be down, or may not accept connections from this address.';
    // Before the first success there is nothing to look at but the form.
    if (!client.everRegistered || client.refused === 'You have left') {
      client = null;
      return welcome(text === 'You have left' ? '' : text);
    }
    return changed();
  }
  const delay = Math.min(30, 2 ** attempts) * (0.75 + Math.random() / 2) * 1000;
  attempts += 1;
  retryAt = Date.now() + delay;
  retryTimer = setTimeout(connect, delay);
  changed();
}

function reconnect() {
  if (!client || socket) return;
  client.refused = null;
  connect();
}

// A connection can die without notice, as when a laptop sleeps.
setInterval(() => {
  if (retryAt) drawLink();
  if (!socket || !client) return;
  const silence = Date.now() - heard;
  if (silence > 120_000) lost(socket);
  else if (silence > 45_000 && client.registered) client.send('PING', 'alive');
}, 1000 * 5);
addEventListener('online', reconnectIfWaiting);
function reconnectIfWaiting() {
  if (retryAt) reconnect();
}

// --- The form

function welcome(problem) {
  $('chat').hidden = true;
  $('welcome').hidden = false;
  $('problem').hidden = !problem;
  $('problem').textContent = problem;
  $('submit').disabled = false;
  $('submit').textContent = 'Connect';
  document.title = 'RelayIRC';
  $($('nick').value ? 'submit' : 'nick').focus();
}

function saved() {
  try {
    return JSON.parse(localStorage.getItem(STORE)) ?? {};
  } catch {
    return {};
  }
}

/** Never includes passwords. */
function save() {
  try {
    localStorage.setItem(STORE, JSON.stringify({
      nick: client.login?.account ?? client.wantedNick,
      channels: client.channels,
      ignored: [...client.ignored.values()],
      alerts: [...client.alerts.values()],
      muted: [...client.muted.values()],
      monitored: [...client.monitored.values()].map((m) => m.nick),
      typing: client.tellTyping,
      notify,
    }));
  } catch {
    // Storage may be turned off. It is only a convenience.
  }
}

$('connect').addEventListener('submit', (event) => {
  event.preventDefault();
  const channels = $('channels').value.split(/[\s,]+/).filter(Boolean)
    .map((name) => (/^[#&]/.test(name) ? name : `#${name}`));
  const nick = $('nick').value.trim();
  if (!nick || /\s|^:/.test(nick)) return welcome('A nickname cannot contain spaces');
  $('problem').hidden = true;
  $('submit').disabled = true;
  $('submit').textContent = 'Connecting…';
  client = new Client({
    nick,
    password: SECURE ? $('password').value : '',
    serverPassword: $('server-password').value,
    channels,
    ignored: saved().ignored,
    alerts: saved().alerts,
    muted: saved().muted,
    monitored: saved().monitored,
    typing: saved().typing,
    secure: SECURE,
  }, (line) => {
    if (socket?.readyState === WebSocket.OPEN) socket.send(line);
  });
  client.onAlert = alertUser;
  client.watching = () => document.hasFocus() && atEnd();
  attempts = 0;
  connect();
});

// --- Drawing

let scheduled = false;
/** Draws soon, once for any number of messages. */
function changed() {
  if (scheduled) return;
  scheduled = true;
  // Not an animation frame: those stop in a hidden tab, and so would the title.
  setTimeout(() => {
    scheduled = false;
    if (client?.everRegistered) draw();
  }, 16);
}

function element(tag, className, ...children) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  node.append(...children);
  return node;
}

function colour(nick) {
  let hash = 0;
  for (const char of lower(nick)) hash = (hash * 31 + char.codePointAt(0)) >>> 0;
  return `n${hash % 8}`;
}

function draw() {
  if ($('chat').hidden) {
    $('welcome').hidden = true;
    $('chat').hidden = false;
    $('password').value = '';
    $('line').focus();
  }
  const active = client.active;
  if (document.hasFocus() && atEnd()) client.seen();
  save();

  $('my-nick').textContent = client.nick + (client.away === null ? '' : ' (away)');
  $('name').textContent = active.name;
  $('topic').replaceChildren(...linked(active.topic));
  $('topic').title = active.topic;
  $('line').placeholder = active.kind === 'server' ? 'Type /join #channel, or /help' : `Message ${active.name}`;

  drawMute();
  drawBuffers();
  drawMembers();
  drawLink();
  drawReplying();
  drawTyping();
  drawNotify();
  drawSearch();
  drawLog();
  seek();
}

/**
 * Shows these items in a list. Those that stay are not touched: a button that
 * is replaced while it is being pressed gets no click.
 */
function arrange(list, items) {
  const wanted = new Set(items);
  for (const old of [...list.children]) if (!wanted.has(old)) old.remove();
  items.forEach((item, i) => {
    if (list.children[i] !== item) list.insertBefore(item, list.children[i] ?? null);
  });
}

/** The list item of each buffer. */
const bufferItems = new WeakMap();

function bufferItem(buffer) {
  if (!bufferItems.has(buffer)) {
    const button = element('button', '', element('span'));
    button.type = 'button';
    button.addEventListener('click', () => show(buffer));
    bufferItems.set(buffer, element('li', '', button));
  }
  return bufferItems.get(buffer);
}

function drawMute() {
  $('share').hidden = !client.canShare || client.active === client.server;
  $('share').disabled = sharing;
  $('share').setAttribute('aria-busy', String(sharing));
  const muted = client.isMuted(client.active);
  const label = `Mute ${client.active.name}`;
  $('mute').hidden = client.active === client.server;
  $('mute').setAttribute('aria-pressed', String(muted));
  $('mute').setAttribute('aria-label', label);
  $('mute').title = muted ? `${client.active.name} is muted` : label;
  $('mute').textContent = muted ? '🔕' : '🔔';
}

$('mute').addEventListener('click', () => {
  client.mute(client.active.name, !client.isMuted(client.active));
  changed();
});

function drawBuffers() {
  let mentions = 0;
  const focused = document.activeElement?.closest('#buffers li');
  const position = focused ? [...$('buffers').children].indexOf(focused) : -1;
  arrange($('buffers'), client.buffers.map((buffer) => {
    const current = buffer === client.active;
    const item = bufferItem(buffer);
    const button = item.firstChild;
    const name = button.firstChild;
    const muted = client.isMuted(buffer);
    if (name.textContent !== buffer.name) name.textContent = buffer.name;
    button.classList.toggle('current', current);
    button.classList.toggle('unread', buffer.unread > 0 && !muted);
    button.classList.toggle('muted', muted);
    button.classList.toggle('gone', buffer.kind === 'channel' && !buffer.joined);
    if (current) button.setAttribute('aria-current', 'true');
    else button.removeAttribute('aria-current');
    button.querySelector('.badge')?.remove();
    if (buffer.unread) {
      const badge = element('span', `badge${buffer.highlight ? ' highlight' : ''}`, String(buffer.unread));
      badge.setAttribute('aria-label', `${buffer.unread} unread`);
      button.append(badge);
    }
    if (buffer.highlight) mentions += 1;
    return item;
  }));
  if (focused && !focused.isConnected) $('buffers').children[position]?.firstChild.focus();
  $('elsewhere').hidden = !client.buffers.some((b) => b !== client.active && b.unread && !client.isMuted(b));
  const count = mentions ? `(${mentions}) ` : '';
  document.title = `${count}${client.active.name} – RelayIRC`;
}

let membersDrawn = '';
/** The list items of the members shown, by nickname. */
let memberItems = new Map();
function drawMembers() {
  const isChannel = client.active.kind === 'channel';
  $('chat').classList.toggle('alone', !isChannel);
  const members = isChannel ? client.members(client.active) : [];
  $('count').textContent = `${members.length} 👤`;
  // Large channels are slow to draw, and seldom change.
  const state = JSON.stringify(members);
  if (state === membersDrawn) return;
  membersDrawn = state;
  const before = memberItems;
  memberItems = new Map(members.map(({ nick, status, absent }) => {
    const item = before.get(nick) ?? memberItem(nick);
    const [symbol, button] = item.children;
    item.className = absent ? 'absent' : '';
    symbol.textContent = status[0] ?? '';
    button.className = absent ? '' : colour(nick);
    button.title = absent ? `${nick} is away` : `Talk to ${nick}`;
    return [nick, item];
  }));
  arrange($('member-list'), [...memberItems.values()]);
}

function memberItem(nick) {
  const button = element('button', '', nick);
  button.type = 'button';
  button.addEventListener('click', () => show(client.open(nick)));
  return element('li', '', element('span', 'symbol'), button);
}

function drawLink() {
  $('link').hidden = client.registered;
  if (client.registered) return;
  const wait = Math.max(0, Math.ceil((retryAt - Date.now()) / 1000));
  let text = 'Connecting…';
  if (client.refused) text = `Disconnected: ${client.refused}.`;
  else if (retryAt) text = `Disconnected. Trying again in ${wait} s.`;
  if ($('link-text').textContent !== text) $('link-text').textContent = text;
  $('retry').hidden = Boolean(socket);
}

const log = $('log');
const rows = $('rows');
let drawnBuffer = null;
let drawnRevision = 0;
let drawnLine = 0;
let drawnDay = '';
/** The latest lines about who comes and goes, if nothing was said since. */
let run = null;
const atEnd = () => log.scrollHeight - log.scrollTop - log.clientHeight < 40;

function drawLog() {
  const buffer = client.active;
  const switched = buffer !== drawnBuffer;
  const follow = switched || atEnd();
  const keep = follow ? null : topRow();
  if (switched || buffer.revision !== drawnRevision) {
    hideTools();
    rows.replaceChildren();
    drawnBuffer = buffer;
    drawnRevision = buffer.revision;
    drawnLine = 0;
    drawnDay = '';
    run = null;
  }
  const hasHistory = client.hasHistory(buffer);
  $('earlier').hidden = !hasHistory || buffer.complete;
  $('earlier').textContent = buffer.loading ? 'Loading…' : 'Load earlier messages';
  $('beginning').hidden = !hasHistory || !buffer.complete;

  // New lines are at the end, so there is no need to look through all.
  let first = buffer.lines.length;
  if (drawnLine) while (first > 0 && buffer.lines[first - 1].id > drawnLine) first -= 1;
  else first = 0;
  const fresh = buffer.lines.slice(first);
  const visible = fresh.filter((line) => !line.hidden);
  const arrived = drawnLine > 0 && visible.length > 0;
  const border = rows.querySelector('.new');
  if (border && border.dataset.before !== String(buffer.firstNew?.id)) border.remove();
  for (const fold of new Set(visible.map(append))) fold?.update();
  // Earlier messages were added later, so the last line may not be the newest.
  for (const { id } of fresh) drawnLine = Math.max(drawnLine, id);
  for (const id of buffer.reacted) {
    const old = rows.querySelector(`[data-msgid="${CSS.escape(id)}"] .reactions`);
    const line = old && buffer.lines.find(({ msgid }) => msgid === id);
    if (line) old.replaceWith(reactions(buffer, line));
  }
  buffer.reacted.clear();
  const unread = switched && rows.querySelector('.new');
  if (unread && log.scrollHeight - unread.offsetTop > log.clientHeight) {
    // Begin where the user has stopped reading.
    log.scrollTop += unread.getBoundingClientRect().top - log.getBoundingClientRect().top;
    $('newer').hidden = false;
    return;
  }
  if (follow) {
    while (rows.childElementCount > MAX_ROWS) rows.firstChild.remove();
    log.scrollTop = log.scrollHeight;
    $('newer').hidden = true;
    return;
  }
  const kept = keep && rows.querySelector(`[data-id="${keep.id}"]`);
  if (kept) log.scrollTop += kept.getBoundingClientRect().top - keep.top;
  if (arrived) $('newer').hidden = false;
}

/** Adds a line at the end. Returns what it was folded into, if anything. */
function append(line) {
  const nodes = row(line);
  if (!line.presence) run = null;
  else if (!run || nodes.length > 1 || run.lines.length >= MAX_FOLDED) run = { lines: [], nodes: [], fold: null };
  if (run) {
    run.lines.push(line);
    if (run.fold) return run.fold;
    run.nodes.push(nodes.at(-1));
  }
  rows.append(...nodes);
  if (!run || run.lines.length < FOLD) return null;
  run.fold = folded(run.lines);
  run.nodes[0].replaceWith(run.fold.node);
  for (const node of run.nodes) node.remove();
  return run.fold;
}

/** One row for several lines, which shows them when it is clicked. */
function folded(lines) {
  const button = element('button');
  button.type = 'button';
  const time = element('time');
  const all = element('div', 'all');
  const node = element('div', 'fold', element('div', 'row event', time, element('p', '', button)), all);
  node.dataset.id = lines[0].id;
  // It is the lines that remember this, as they outlive the row.
  let open = lines.some((line) => line.unfolded);
  const update = () => {
    setTime(time, lines.at(-1).time);
    button.textContent = summary(lines.map((line) => line.presence));
    button.setAttribute('aria-expanded', String(open));
    if (open) all.append(...lines.slice(all.childElementCount).map(lineRow));
    else all.replaceChildren();
  };
  button.addEventListener('click', () => {
    open = !open;
    for (const line of lines) line.unfolded = open;
    update();
  });
  return { node, update };
}

/** The first row in view, which is to stay where it is. */
function topRow() {
  const edge = log.getBoundingClientRect().top;
  for (const node of rows.children) {
    const { top, bottom } = node.getBoundingClientRect();
    if (node.dataset.id && bottom > edge) return { id: node.dataset.id, top };
  }
  return null;
}

function loadOlder() {
  if (!client) return;
  client.loadOlder(client.active);
  changed();
}

function row(line) {
  const nodes = [];
  const day = line.time.toLocaleDateString(undefined, { weekday: 'long', day: 'numeric', month: 'long', year: 'numeric' });
  if (day !== drawnDay) {
    drawnDay = day;
    nodes.push(element('div', 'day', day));
  }
  if (line === client.active.firstNew) {
    const border = element('div', 'new', 'New messages');
    border.dataset.before = line.id;
    nodes.push(border);
  }
  nodes.push(lineRow(line));
  return nodes;
}

function setTime(node, time) {
  node.textContent = time.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
  node.dateTime = time.toISOString();
}

function lineRow(line) {
  const time = element('time');
  setTime(time, line.time);
  const content = element('p');
  if (line.from) {
    content.append(element('span', `from ${colour(line.from)}`, line.kind === 'action' ? `* ${line.from}` : line.from), ' ');
  }
  if (line.replyTo) content.prepend(quote(client.active, line));
  content.append(element('span', 'text', ...formatted(line)));
  content.append(...pictures(line));
  if (line.edited && !line.deleted) content.append(' ', element('span', 'edited', '(edited)'));
  const node = element('div', `row ${line.kind}`, time, content);
  node.classList.toggle('highlight', line.highlight);
  node.classList.toggle('deleted', line.deleted);
  node.dataset.id = line.id;
  if (line.msgid) {
    node.dataset.msgid = line.msgid;
    node.append(reactions(client.active, line));
  }
  expectPreview(line, node);
  return node;
}

/** The text of a message as nodes. */
function formatted(line) {
  return pieces(line).flatMap(([text, style]) => {
    const parts = linked(text);
    if (!Object.keys(style).length) return parts;
    const names = ['bold', 'italic', 'underline', 'struck', 'reversed'].filter((name) => style[name]);
    if (style.front < 16 && !style.spoiler) names.push(`front${style.front}`);
    if (style.front < 16 && style.back < 16 && !style.spoiler) names.push(`back${style.back}`);
    const shown = element(style.code ? 'code' : 'span', names.join(' '), ...parts);
    if (!style.spoiler) return shown;
    shown.classList.add('spoiler');
    if (line.revealed) return shown;
    const cover = element('button', 'spoiler', '▒▒▒');
    cover.type = 'button';
    cover.title = 'Show the spoiler';
    cover.setAttribute('aria-label', 'Show the spoiler');
    cover.addEventListener('click', () => {
      line.revealed = true;
      cover.closest('.row').replaceWith(lineRow(line));
    });
    return cover;
  });
}

/** Text of a message that may be acted on: without what is to be a surprise. */
function openText(line) {
  if (!line.from) return '';
  const open = pieces(line).filter(([, style]) => !style.spoiler || line.revealed);
  return open.map(([text]) => text).join('');
}

/** Changes the height of something without moving what the user is reading. */
function steadily(change) {
  const [follow, top] = [atEnd(), topRow()];
  change();
  const kept = top && rows.querySelector(`[data-id="${top.id}"]`);
  if (follow) log.scrollTop = log.scrollHeight;
  else if (kept) log.scrollTop += kept.getBoundingClientRect().top - top.top;
}

/** Asks about links only once they are in view. */
const inView = new IntersectionObserver((entries) => {
  for (const { isIntersecting, target } of entries) {
    if (!isIntersecting) continue;
    inView.unobserve(target);
    if (client) showPreview(target);
  }
}, { root: log });
const awaited = new WeakMap();

async function showPreview(row) {
  const url = awaited.get(row);
  const page = await client.preview(url);
  if (!page || !row.isConnected) return;
  const card = element('a', 'preview', element('span', 'host', page.host), element('span', 'title', page.title));
  if (page.description) card.append(element('span', 'description', page.description));
  card.href = url;
  card.target = '_blank';
  card.rel = 'noopener noreferrer';
  steadily(() => row.querySelector('p').append(card));
}

/** Has a row show what its first link is about, if the server can tell. */
function expectPreview(line, row) {
  if (line.hidden || line.deleted || !client.canPreview(client.active)) return;
  const url = links(openText(line)).map((part) => part.url).find((url) => url && !url.startsWith(IMAGES));
  if (!url) return;
  awaited.set(row, url);
  inView.observe(row);
}

/** The images that a message links to. */
function pictures(line) {
  return images(openText(line), IMAGES).map((url) => {
    const picture = element('img');
    picture.alt = `Image from ${line.from}`;
    picture.loading = 'lazy';
    picture.src = url;
    const link = element('a', 'shared', picture);
    link.href = url;
    link.target = '_blank';
    link.rel = 'noopener noreferrer';
    picture.addEventListener('error', () => {
      steadily(() => link.replaceWith(element('span', 'missing', 'This image is no longer there')));
    });
    return link;
  });
}

function quote(buffer, line) {
  const original = client.answered(buffer, line);
  let text = 'an earlier message';
  if (original) text = original.hidden ? 'someone you ignore' : `${original.from}: ${veiled(original)}`;
  const button = element('button', 'quote', `↩ ${text}`);
  button.type = 'button';
  button.addEventListener('click', () => {
    if (original) rows.querySelector(`[data-id="${original.id}"]`)?.scrollIntoView({ block: 'center' });
  });
  return button;
}

function reactions(buffer, line) {
  return element('div', 'reactions', ...client.reactionsTo(buffer, line).map(({ emoji, nicks, own }) => {
    const button = element('button', '', `${emoji} ${nicks.length}`);
    button.type = 'button';
    button.title = nicks.join(', ');
    button.setAttribute('aria-label', `${emoji} from ${nicks.join(', ')}`);
    button.setAttribute('aria-pressed', String(own));
    button.addEventListener('click', () => client.toggleReaction(buffer, line, emoji));
    return button;
  }));
}

// --- Answering a message

const tools = $('tools');
/** The line that the buttons are about. */
let chosen = null;

/** One set of buttons, beside the message that is pointed at or tapped. */
function showTools(event) {
  const node = event.target.closest('.row');
  const line = node && client.active.lines.find(({ id }) => String(id) === node.dataset.id);
  if (!client.canAnswer(client.active, line)) return hideTools();
  chosen = line;
  $('edit').hidden = !client.canEdit(client.active, line);
  $('delete').hidden = !client.canDelete(client.active, line);
  tools.hidden = false;
  const top = node.getBoundingClientRect().top - $('conversation').getBoundingClientRect().top;
  tools.style.top = `${Math.max(log.offsetTop, top - tools.offsetHeight * 0.6)}px`;
}

function hideTools() {
  chosen = null;
  tools.hidden = true;
}

function answer(action) {
  const line = chosen;
  hideTools();
  if (line) action(client.active, line);
  changed();
}

tools.append(...EMOJI.map((emoji) => {
  const button = element('button', '', emoji);
  button.type = 'button';
  button.setAttribute('aria-label', `React with ${emoji}`);
  button.addEventListener('click', () => answer((buffer, line) => client.toggleReaction(buffer, line, emoji)));
  return button;
}));
$('reply').addEventListener('click', () => {
  answer((buffer, line) => {
    buffer.editing = null;
    buffer.replying = line;
  });
  $('line').focus();
});
$('edit').addEventListener('click', () => {
  answer(startEditing);
  $('line').focus();
});
$('delete').addEventListener('click', () => {
  answer((buffer, line) => {
    if (confirm(`Delete this message for everyone?\n\n${line.from}: ${veiled(line)}`)) client.delete(buffer, line);
  });
});
rows.addEventListener('pointerover', (event) => { if (event.pointerType === 'mouse') showTools(event); });
rows.addEventListener('click', (event) => {
  // Selecting text ends with a click as well.
  if (!event.target.closest('a, button') && getSelection().isCollapsed) showTools(event);
});
$('conversation').addEventListener('pointerleave', (event) => { if (event.pointerType === 'mouse') hideTools(); });

function drawReplying() {
  // Someone may have deleted the message.
  endEditing();
  const { replying, editing } = client.active;
  $('replying').hidden = !replying && !editing;
  if (replying) $('replying-to').textContent = `Replying to ${replying.from}: ${veiled(replying)}`;
  if (editing) $('replying-to').textContent = `Editing: ${editing.text}`;
}

/** What was being written in a conversation when the user began to edit a message. */
const unsent = new WeakMap();

function startEditing(buffer, message) {
  if (!unsent.has(buffer)) unsent.set(buffer, line.value);
  buffer.replying = null;
  buffer.editing = message;
  fill(marked(message).replace(/^\//, '//'));
}

/** Once a message is no longer being edited, goes back to what was there before. */
function endEditing() {
  const buffer = client.active;
  if (buffer.editing || !unsent.has(buffer)) return;
  fill(unsent.get(buffer));
  unsent.delete(buffer);
}

let typingTimer = 0;
function drawTyping() {
  const nicks = client.whoTypes(client.active);
  let text = nicks.length > 3 ? 'Several people are typing…' : '';
  if (nicks.length === 1) text = `${nicks[0]} is typing…`;
  else if (!text && nicks.length) text = `${nicks.join(', ')} are typing…`;
  $('typing').textContent = text;
  // They may stop without telling.
  clearTimeout(typingTimer);
  if (nicks.length) typingTimer = setTimeout(changed, 1000);
}

// --- Searching

let searchOpen = false;
let drawnSearch = null;
let drawnResults = -1;
/** The message to go to, once it is loaded: { buffer, msgid, id }. */
let seeking = null;

function openSearch(open) {
  searchOpen = open;
  if (!open) client.search = null;
  seeking = null;
  changed();
}

function drawSearch() {
  const { search } = client;
  if (search && search !== drawnSearch) {
    // It may have been started with a command.
    searchOpen = true;
    $('search-text').value = search.input;
    $('search-all').checked = !search.buffer;
  }
  $('search').hidden = !searchOpen;
  $('show-search').setAttribute('aria-expanded', String(searchOpen));
  if (search === drawnSearch && search?.revision === drawnResults) return;
  drawnSearch = search;
  drawnResults = search?.revision;
  const { results } = client;
  const where = search?.buffer ? ` in ${search.buffer.name}` : '';
  const count = results.length === 1 ? '1 message' : `${results.length || 'No'} messages`;
  let state = search ? `${count}${where}` : '';
  if (search?.waiting) state = 'Searching…';
  if (search?.problem) state += `. The server did not search: ${search.problem}`;
  $('search-state').textContent = state;
  $('search-results').replaceChildren(...results.map((result) => {
    const { name, line } = result;
    const time = line.time.toLocaleString([], { dateStyle: 'medium', timeStyle: 'short' });
    const place = search.buffer ? time : `${name}, ${time}`;
    const button = element('button', '', element('span', 'where', place),
      element('span', `from ${colour(line.from)}`, line.from), ' ', veiled(line));
    button.type = 'button';
    button.addEventListener('click', () => goTo(result));
    return element('li', '', button);
  }));
}

function goTo({ name, line: { msgid, id } }) {
  const buffer = name === client.server.name ? client.server : client.open(name);
  show(buffer);
  seeking = { buffer, msgid, id };
}

/** Scrolls to the message looked for, loading earlier ones until it is there. */
function seek() {
  if (!seeking) return;
  const { buffer, msgid, id } = seeking;
  if (buffer !== client.active) {
    seeking = null;
    return;
  }
  const selector = msgid ? `[data-msgid="${CSS.escape(msgid)}"]` : `[data-id="${id}"]`;
  const node = rows.querySelector(selector);
  if (node) {
    seeking = null;
    rows.querySelector('.found')?.classList.remove('found');
    node.classList.add('found');
    node.scrollIntoView({ block: 'center' });
  } else if (client.hasHistory(buffer) && !buffer.complete) {
    client.loadOlder(buffer);
  } else {
    seeking = null;
    client.info('This message is no longer there');
    changed();
  }
}

$('show-search').addEventListener('click', () => {
  openSearch(!searchOpen);
  if (!searchOpen) return;
  // Now rather than soon, so that a phone shows its keyboard.
  $('search').hidden = false;
  $('search-text').value = '';
  $('search-all').checked = client.active === client.server;
  $('search-text').focus();
});
$('end-search').addEventListener('click', () => { openSearch(false); line.focus(); });
$('search-text').addEventListener('keydown', (event) => {
  if (event.key !== 'Escape') return;
  openSearch(false);
  line.focus();
});
$('search-form').addEventListener('submit', (event) => {
  event.preventDefault();
  const everywhere = $('search-all').checked || client.active === client.server;
  try {
    client.startSearch($('search-text').value, everywhere ? null : client.active);
  } catch (error) {
    $('search-state').textContent = error.message;
  }
  changed();
});

// --- Notifications

let notify = saved().notify === true;
const canNotify = 'Notification' in globalThis && isSecureContext;

function drawNotify() {
  const on = notify && Notification.permission === 'granted';
  $('notify').hidden = !canNotify;
  if (!canNotify) return;
  $('notify').setAttribute('aria-pressed', String(on));
  $('notify').textContent = `Notifications: ${on ? 'on' : 'off'}`;
}

/** For mentions, answers and private messages while the user is elsewhere. */
function alertUser(buffer, line) {
  if (!canNotify || !notify || Notification.permission !== 'granted' || document.hasFocus()) return;
  try {
    const { from } = line;
    const title = buffer.kind === 'channel' ? `${from} in ${buffer.name}` : from;
    // A newer one replaces that of the same conversation.
    const shown = new Notification(title, { body: veiled(line), tag: buffer.name });
    shown.onclick = () => {
      window.focus();
      if (client?.buffers.includes(buffer)) show(buffer);
      shown.close();
    };
  } catch {
    // Some phones have the interface, but allow it only to installed apps.
    notify = false;
    client.info('This browser does not allow notifications from web pages');
  }
}

$('notify').addEventListener('click', async () => {
  const on = notify && Notification.permission === 'granted';
  notify = !on && await Notification.requestPermission() === 'granted';
  if (!client) return;
  if (!on && !notify) client.info('Notifications are blocked. Allow them for this page in the settings of your browser');
  changed();
});

function cancelReply() {
  client.active.replying = null;
  client.active.editing = null;
  endEditing();
  changed();
  $('line').focus();
}
$('no-reply').addEventListener('click', cancelReply);

/** Text is only ever added as text, never as HTML. */
function linked(text) {
  return links(text).map((part) => {
    if (typeof part === 'string') return part;
    const link = element('a', '', part.url);
    link.href = part.url;
    link.target = '_blank';
    link.rel = 'noopener noreferrer';
    return link;
  });
}

// --- The user

const drafts = new WeakMap();
const typed = [];
let recalled = 0;
let completion = null;
const line = $('line');

function fill(text) {
  line.value = text;
  fit();
}

/** As high as what was typed, up to what the style allows. */
function fit() {
  line.style.height = 'auto';
  line.style.height = `${line.scrollHeight + line.offsetHeight - line.clientHeight}px`;
}

function show(buffer) {
  toggle('buffers-open', false);
  toggle('members-open', false);
  switching(() => client.show(buffer));
  line.focus();
}

/** Keeps an unfinished message with the conversation it was meant for. */
function switching(action) {
  const before = client.active;
  action();
  if (client.active !== before) {
    drafts.set(before, line.value);
    fill(drafts.get(client.active) ?? '');
  }
  changed();
}

$('compose').addEventListener('submit', (event) => {
  event.preventDefault();
  const text = line.value;
  if (!text.trim()) return;
  // Not the passwords of accounts.
  if (!/^\/(register|passwd)\b/i.test(text)) typed.push(text);
  recalled = typed.length;
  completion = null;
  // A message that could not be sent is not lost.
  if (client.registered || text.startsWith('/')) fill('');
  const { active } = client;
  let done = true;
  switching(() => { done = client.input(text); });
  // It was too long, for example.
  if (!done && client.active === active && !/^\/[^/ ]/.test(text)) fill(text);
  endEditing();
  log.scrollTop = log.scrollHeight;
  if (client.refused === 'You have left') {
    if (socket) setTimeout(lost, 300, socket);
    else {
      client = null;
      clearTimeout(retryTimer);
      retryAt = 0;
      welcome('');
    }
  }
});

// --- Sharing images

let sharing = false;

/** Sends images to the conversation on screen, one after the other. */
async function share(files) {
  if (!files.length || sharing || !client) return;
  const sender = client;
  const buffer = client.active;
  sharing = true;
  changed();
  try {
    if (!sender.canShare) throw new Error('Log in to an account to share images, if this server allows it');
    if (buffer === sender.server) throw new Error('This is not a conversation. /join a channel first');
    for (const file of files) {
      const picture = await prepare(file, sender.imageSize);
      const permit = await sender.permit();
      const response = await fetch(new URL('images', import.meta.url), {
        method: 'POST',
        body: picture,
        headers: { Authorization: `Bearer ${permit}` },
      }).catch(() => { throw new Error('The image could not be uploaded'); });
      const answer = (await response.text()).trim();
      if (response.status !== 201) {
        // A web server in between may answer with a page of its own.
        throw new Error(answer.length < 200 && !answer.includes('<') ? answer : `The image was refused (${response.status})`);
      }
      if (client !== sender || !sender.buffers.includes(buffer)) return;
      sender.say(buffer, IMAGES + answer);
    }
  } catch (error) {
    if (client === sender) sender.error(error.message, sender.buffers.includes(buffer) ? buffer : sender.active);
  } finally {
    sharing = false;
    changed();
  }
}

const areImages = (files) => files.length > 0 && [...files].every(({ type }) => type.startsWith('image/'));
$('share').addEventListener('click', () => $('files').click());
$('files').addEventListener('change', () => {
  const files = [...$('files').files];
  // So that the same one can be chosen again.
  $('files').value = '';
  share(files);
  line.focus();
});
line.addEventListener('paste', (event) => {
  const { files } = event.clipboardData;
  // Some programs add a picture of the text that was copied.
  if (!areImages(files) || event.clipboardData.types.includes('text/plain')) return;
  event.preventDefault();
  share([...files]);
});
const area = $('conversation');
const dropping = (on) => area.classList.toggle('dropping', on);
area.addEventListener('dragover', (event) => {
  if (!event.dataTransfer.types.includes('Files')) return;
  event.preventDefault();
  dropping(true);
});
area.addEventListener('dragleave', (event) => { if (!area.contains(event.relatedTarget)) dropping(false); });
area.addEventListener('drop', (event) => {
  dropping(false);
  if (!event.dataTransfer.types.includes('Files')) return;
  // Or else the browser would open it, and leave.
  event.preventDefault();
  const { files } = event.dataTransfer;
  if (areImages(files)) share([...files]);
  else {
    client.error('Only images can be shared');
    changed();
  }
});

line.addEventListener('keydown', (event) => {
  if (event.isComposing) return;
  if (event.key === 'Tab' && !event.shiftKey && line.value) {
    event.preventDefault();
    if (!completion) {
      const { start, options } = client.complete(line.value, line.selectionStart);
      if (!options.length) return;
      completion = { start, options, next: 0, after: line.value.slice(line.selectionStart) };
    }
    const { start, options, after } = completion;
    const before = line.value.slice(0, start) + options[completion.next];
    completion.next = (completion.next + 1) % options.length;
    fill(before + after);
    line.setSelectionRange(before.length, before.length);
    return;
  }
  completion = null;
  const mark = { b: '**', i: '*' }[event.key.toLowerCase()];
  if (mark && (event.ctrlKey || event.metaKey) && !event.altKey && !event.shiftKey) {
    event.preventDefault();
    const { selectionStart: start, selectionEnd: end, value } = line;
    line.setRangeText(mark + value.slice(start, end) + mark, start, end);
    line.setSelectionRange(start + mark.length, end + mark.length);
    fit();
    return;
  }
  if (event.key === 'Enter' && !event.shiftKey) {
    event.preventDefault();
    $('compose').requestSubmit();
    return;
  }
  if (event.key === 'Escape') return cancelReply();
  if (event.key === 'PageUp' || event.key === 'PageDown') {
    event.preventDefault();
    log.scrollBy(0, log.clientHeight * (event.key === 'PageUp' ? -0.9 : 0.9));
    return;
  }
  // Within several lines, these move between them.
  const beyond = event.key === 'ArrowUp' ? line.value.slice(0, line.selectionStart) : line.value.slice(line.selectionEnd);
  if ((event.key === 'ArrowUp' || event.key === 'ArrowDown') && !beyond.includes('\n')) {
    event.preventDefault();
    const next = recalled + (event.key === 'ArrowUp' ? -1 : 1);
    if (next < 0 || next > typed.length) return;
    if (recalled === typed.length) drafts.set(typed, line.value);
    recalled = next;
    fill(typed[next] ?? drafts.get(typed) ?? '');
  }
});
line.addEventListener('input', () => {
  completion = null;
  fit();
  client.typing(client.active, line.value);
});

function toggle(name, on) {
  const button = $(name === 'buffers-open' ? 'show-buffers' : 'show-members');
  button.setAttribute('aria-expanded', String($('chat').classList.toggle(name, on)));
}
$('show-buffers').addEventListener('click', () => { toggle('members-open', false); toggle('buffers-open'); });
$('show-members').addEventListener('click', () => { toggle('buffers-open', false); toggle('members-open'); });
log.addEventListener('click', () => { toggle('buffers-open', false); toggle('members-open', false); });
log.addEventListener('scroll', () => {
  hideTools();
  if (atEnd() && !$('newer').hidden) { $('newer').hidden = true; changed(); }
  if (log.scrollTop < 150) loadOlder();
});
$('earlier').addEventListener('click', loadOlder);
$('newer').addEventListener('click', () => { log.scrollTop = log.scrollHeight; line.focus(); });
$('retry').addEventListener('click', reconnect);
$('leave').addEventListener('click', () => {
  fill('/quit');
  $('compose').requestSubmit();
});
addEventListener('focus', () => { if (client) changed(); });
// Opening the keyboard on a phone must not hide the newest messages.
let height = log.clientHeight;
new ResizeObserver(() => {
  const was = height;
  height = log.clientHeight;
  if (log.scrollHeight - log.scrollTop - was < 40) log.scrollTop = log.scrollHeight;
}).observe(log);

const { nick = '', channels = ['#lobby'] } = saved();
// The user may have been faster than this file.
$('nick').value ||= nick;
$('channels').value ||= channels.join(' ');
$('password-field').hidden = !SECURE;
$('insecure').hidden = SECURE;
welcome('');
