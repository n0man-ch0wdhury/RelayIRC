// Run with: node --test crates/relayirc-server/tests/web/irc.test.mjs
import assert from 'node:assert/strict';
import { mock, test } from 'node:test';
import { coloured, marked, read, unfinished, veiled, write } from '../../web/format.js';
import { Client, build, clean, contains, images, links, lower, mentions, parse, split, summary } from '../../web/irc.js';

function start(options = {}) {
  const sent = [];
  const client = new Client({ nick: 'me', channels: ['#c'], secure: true, ...options }, (l) => sent.push(l));
  const feed = (...lines) => lines.forEach((l) => client.receive(l));
  const take = () => sent.splice(0);
  return { client, feed, take };
}

function joined() {
  const all = start();
  all.client.opened();
  all.feed('CAP * LS :echo-message away-notify draft/account-registration', 'CAP * ACK :echo-message away-notify',
    ':s 001 me :Welcome', ':me!u@h JOIN #c', ':s 353 me = #c :@op me +vic alice', ':s 366 me #c :End', ':s 315 me #c :End');
  all.take();
  return all;
}

const last = (buffer) => buffer.lines.at(-1);

test('parsing and building', () => {
  const message = parse('@time=x;note=a\\sb\\:c\\\\ :bob!u@h privmsg #c :hi  there \r\n');
  assert.equal(message.tags.get('note'), 'a b;c\\');
  assert.deepEqual([message.from, message.isUser, message.command], ['bob', true, 'PRIVMSG']);
  assert.deepEqual(message.params, ['#c', 'hi  there ']);
  assert.deepEqual(parse('X a  b :').params, ['a', 'b', '']);
  assert.equal(build('TOPIC', '#c', 'a b'), 'TOPIC #c :a b');
  assert.equal(build('AWAY', ':)'), 'AWAY ::)');
  assert.throws(() => build('KICK', 'a b', 'c'));
  assert.throws(() => build('AWAY', 'x\r\nQUIT'));
  assert.equal(lower('A[]\\~Z'), 'a{}|^z');
});

test('text', () => {
  assert.equal(clean('\x02bold\x02 \x0304,12red\x03 \u202eevil'), 'bold red evil');
  assert.equal(clean('\x0312 \x04FF0000,00ff00x \x03,5 a\u2066b \u{1f468}\u200d\u{1f467}'), ' x ,5 ab \u{1f468}\u200d\u{1f467}');
  assert.deepEqual(split('aaa bbb ccc', 8), ['aaa bbb', 'ccc']);
  assert.deepEqual(split('éééé', 5), ['éé', 'éé']);
  assert.ok(mentions('hi Bob, ok', 'bob') && !mentions('bobby', 'bob') && mentions('bobby bob', 'bob'));
  assert.deepEqual(links('see (https://a.b/c_(d)). javascript:alert(1)'),
    ['see (', { url: 'https://a.b/c_(d)' }, '). javascript:alert(1)']);
});

test('the nickname is claimed only after logging in', () => {
  const { client, feed, take } = start({ password: 'sécret' });
  client.opened();
  feed('CAP * LS * :batch', 'CAP * LS :sasl=PLAIN echo-message');
  assert.deepEqual(take(), ['CAP LS 302', 'CAP REQ :echo-message batch sasl']);
  feed('CAP * ACK :echo-message batch sasl', 'AUTHENTICATE +');
  const [, data] = take();
  assert.equal(Buffer.from(data.split(' ')[1], 'base64').toString(), '\0me\0sécret');
  feed(':s 900 * * me :You are now logged in as me', ':s 903 * :ok');
  assert.deepEqual(take(), ['NICK me', 'USER web 0 * me', 'CAP END']);
  feed(':s 001 me :Welcome');
  assert.deepEqual(take(), [], 'other devices may be there already');
  feed(':s 376 me :End');
  assert.deepEqual(take(), ['JOIN #c']);
});

test('a refused login ends the attempt', () => {
  const { client, feed, take } = start({ password: 'x' });
  client.opened();
  feed('CAP * LS :sasl', 'CAP * ACK :sasl', ':s 904 * :no');
  assert.match(client.refused, /Wrong/);
  assert.ok(!take().includes('CAP END'));
  const other = start({ password: 'x' });
  other.feed('CAP * LS :batch');
  assert.match(other.client.refused, /does not offer/);
});

test('members', () => {
  const { client, feed } = joined();
  const names = () => client.members(client.active).map((m) => m.status + m.nick).join(' ');
  assert.equal(names(), '@op +vic alice me');
  feed(':op!u@h MODE #c +ob-v alice *!*@x vic', ':vic!u@h NICK Zed', ':op!u@h QUIT :bye');
  assert.equal(names(), '@alice me Zed');
  feed(':Zed!u@h AWAY :tea');
  assert.ok(client.members(client.active).find((m) => m.nick === 'Zed').absent);
  feed(':alice!u@h KICK #c me :out');
  assert.match(last(client.active).text, /kicked by alice \(out\)/);
  assert.deepEqual(client.channels, []);
});

test('messages', () => {
  const { client, feed, take } = joined();
  const channel = client.active;
  client.input('hello');
  assert.deepEqual(take(), ['PRIVMSG #c :hello']);
  assert.equal(last(channel).kind, 'event', 'shown only once echoed');
  feed('@msgid=1 :me!u@h PRIVMSG #c :hello');
  assert.ok(last(channel).own);
  client.show(client.server);
  feed('@msgid=2 :op!u@h PRIVMSG #c :hey Me!', '@msgid=2 :op!u@h PRIVMSG #c :hey Me!');
  assert.deepEqual([channel.unread, channel.highlight], [1, true]);
  feed(':op!u@h PRIVMSG me :\x01ACTION waves\x01');
  assert.deepEqual([client.find('op').kind, last(client.find('op')).kind], ['query', 'action']);
  client.show(channel);
  client.input('//slash');
  client.input('/me ' + 'x'.repeat(600));
  const lines = take();
  assert.equal(lines[0], 'PRIVMSG #c :/slash');
  assert.ok(lines.length === 3 && lines.every((l) => l.length < 480));
});

test('earlier messages', () => {
  const { client, feed, take } = start({ password: 'password' });
  const connect = () => {
    client.opened();
    feed('CAP * LS :sasl batch draft/chathistory', 'CAP * ACK :sasl batch draft/chathistory',
      ':s 900 * * me :in', ':s 903 * :ok', ':s 001 me :Welcome');
    take();
    feed(':me!u@h JOIN #c');
    return take();
  };
  const reply = (end, ...ids) => feed(`${end ? '@draft/chathistory-end ' : ''}BATCH +h chathistory #C`,
    ...ids.map((n) => `@batch=h;msgid=${n} :op!u@h PRIVMSG #c :m${n}`), 'BATCH -h');
  assert.deepEqual(connect(), ['CHATHISTORY LATEST #c * 50']);
  const channel = client.active;
  const texts = () => channel.lines.map((l) => l.text).join(' ');
  feed('@msgid=9 :op!u@h PRIVMSG #c :m9');
  reply(false, 7, 8, 9);
  assert.equal(texts(), 'm7 m8 me joined m9');
  assert.equal(channel.unread, 1, 'only the new one');
  client.loadOlder(channel);
  client.loadOlder(channel);
  assert.deepEqual(take(), ['CHATHISTORY BEFORE #c msgid=7 100'], 'one at a time');
  reply(true, 5, 6);
  assert.equal(texts(), 'm5 m6 m7 m8 me joined m9');
  client.loadOlder(channel);
  assert.deepEqual(take(), [], 'there are no more');

  // Coming back fills exactly the gap, however many pages it takes.
  client.closed();
  assert.deepEqual(connect(), ['CHATHISTORY AFTER #c msgid=9 100']);
  feed('@msgid=13 :op!u@h PRIVMSG #c :m13');
  reply(false, 10, 11);
  assert.deepEqual(take(), ['CHATHISTORY AFTER #c msgid=11 100']);
  reply(true, 12, 13);
  assert.ok(texts().endsWith('m9 Disconnected m10 m11 m12 me joined m13'), texts());
  assert.equal(channel.unread, 5);

  // Guests have none.
  const guest = joined();
  guest.client.caps.add('draft/chathistory');
  guest.client.loadOlder(guest.client.active);
  assert.deepEqual(guest.take(), []);
});

test('commands', () => {
  const { client, take } = joined();
  for (const [typed, expected] of [
    ['/topic new one', 'TOPIC #c :new one'],
    ['/kick #d bob be nice', 'KICK #d bob :be nice'],
    ['/mode +o bob', 'MODE #c +o bob'],
    ['/join lobby', 'JOIN #lobby'],
    ['/kline 2h bob spam', 'KLINE 2h bob spam'],
    ['/register pass word', 'REGISTER * * :pass word'],
    ['/part bye', 'PART #c bye'],
  ]) {
    client.input(typed);
    assert.deepEqual(take(), [expected], typed);
  }
  for (const wrong of ['/constructor', '/whois', '/nick :x y']) {
    client.input(wrong);
    if (wrong !== '/nick :x y') assert.deepEqual(take(), [], wrong);
  }
  assert.deepEqual(client.complete('al', 2), { start: 0, options: ['alice: '] });
  assert.deepEqual(client.complete('hi al', 5).options, ['alice ']);
});

test('changing the password', () => {
  const { client, feed, take } = joined();
  client.input('/passwd old one');
  assert.deepEqual(take(), []);
  assert.match(last(client.active).text, /Log in first/);
  feed(':s 900 me me!u@h me :in');
  client.input('/passwd old one');
  feed(':s PASSWD CONTINUE me :Next');
  assert.equal(client.login, null, 'the old one is not saved as the new');
  client.input('/passwd new one');
  assert.deepEqual(take(), ['PASSWD :old one', 'PASSWD :new one']);
  feed(':s PASSWD SUCCESS me :Done');
  assert.deepEqual(client.login, { account: 'me', password: 'new one' });
  client.input('/passwd wrong');
  feed(':s FAIL PASSWD WRONG_PASSWORD me :No');
  assert.equal(client.login.password, 'new one');
});

test('coming back', () => {
  const { client, feed, take } = joined();
  client.input('/away tea');
  client.closed();
  client.opened();
  client.closed();
  client.opened();
  feed('CAP * LS :', ':s 433 * me :in use');
  assert.equal(take().at(-1), 'NICK me_');
  feed(':s 001 me_ :Welcome');
  assert.deepEqual(take(), ['AWAY tea', 'JOIN #c']);
  client.show(client.server);
  feed(':me_!u@h JOIN #c');
  assert.equal(client.active, client.server, 'does not take the focus');
  take();
  feed(':me!u@h QUIT :Ping timeout');
  assert.deepEqual(take(), ['NICK me']);
  feed('ERROR :Replaced by the account owner');
  assert.match(client.refused, /Replaced/);
});

test('sharing channels with other devices', () => {
  const { client, feed, take } = start({ password: 'secret', channels: ['#b', '#new'] });
  const connect = (...channels) => {
    client.opened();
    feed('CAP * LS :sasl', 'CAP * ACK :sasl', ':s 900 * * me :in', ':s 903 * :ok', ':s 001 name :Welcome');
    feed(...channels.map((c) => `:name!u@h JOIN ${c}`));
    take();
    feed(':s 376 name :End');
  };
  connect('#a', '#b', '#z');
  assert.equal(client.nick, 'name');
  assert.deepEqual(take(), ['JOIN #new'], 'and no NICK, which would rename the others');
  assert.equal(client.active.name, '#b', 'one that was asked for');
  feed(':name!u@h JOIN #new');
  assert.equal(client.active.name, '#new');

  // Meanwhile, another device leaves one and joins one.
  client.closed();
  connect('#a', '#b', '#new', '#other');
  assert.deepEqual(take(), []);
  assert.match(last(client.find('#z')).text, /on another device/);
  assert.deepEqual(client.channels, ['#a', '#b', '#new', '#other']);
  assert.equal(client.active.name, '#new');

  // After a restart of the server, nobody is in any channel.
  client.closed();
  connect();
  assert.deepEqual(take(), ['JOIN #a', 'JOIN #b', 'JOIN #new', 'JOIN #other']);

  feed(':name!u@h PRIVMSG bob :from my phone');
  assert.equal(last(client.find('bob')).text, 'from my phone');
  assert.equal(client.find('bob').unread, 0);
});

test('private conversations', () => {
  const { client, feed, take } = start({ password: 'secret', channels: [] });
  const connect = () => {
    client.opened();
    feed('CAP * LS :sasl draft/chathistory', 'CAP * ACK :sasl draft/chathistory', ':s 900 * * me :in',
      ':s 903 * :ok', ':s 001 me :Welcome');
    take();
    feed(':s 376 me :End');
    return take();
  };
  const page = (...lines) => feed('BATCH +h chathistory bob', ...lines.map((l) => `@batch=h;${l}`), 'BATCH -h');
  const time = (n) => `time=2026-01-01T00:00:0${n}.000Z`;
  assert.deepEqual(connect(), ['CHATHISTORY TARGETS timestamp=1970-01-01T00:00:00.000Z timestamp=2100-01-01T00:00:00.000Z 100']);
  feed(':s BATCH +t draft/chathistory-targets', '@batch=t :s CHATHISTORY TARGETS bob 2026-01-01T00:00:02.000Z', ':s BATCH -t');
  assert.match(take()[0], /^CHATHISTORY LATEST bob \* \d+$/);
  page(`msgid=1;${time(1)} :bob!u@h PRIVMSG me :old`, `msgid=2;relayirc/missed;${time(2)} :bob!u@h PRIVMSG me :new`);
  const bob = client.find('bob');
  assert.deepEqual([bob.unread, bob.highlight], [1, true], 'another device has the first');

  // Back after a while, with something new since then.
  client.closed();
  assert.deepEqual(connect(), ['CHATHISTORY TARGETS timestamp=2026-01-01T00:00:02.000Z timestamp=2100-01-01T00:00:00.000Z 100']);
  feed(`@msgid=5;${time(5)} :bob!u@h PRIVMSG me :live`);
  feed('@batch=t :s CHATHISTORY TARGETS bob 2026-01-01T00:00:05.000Z');
  assert.deepEqual(take(), ['CHATHISTORY AFTER bob msgid=2 100'], 'not after the live one');
  page(`msgid=3;${time(3)} :me!u@h PRIVMSG bob :from my phone`);
  assert.deepEqual(take(), ['CHATHISTORY AFTER bob msgid=3 100']);
  feed('@draft/chathistory-end BATCH +h chathistory bob', `@batch=h;msgid=4;relayirc/missed;${time(4)} :bob!u@h PRIVMSG me :four`,
    `@batch=h;msgid=5;relayirc/missed;${time(5)} :bob!u@h PRIVMSG me :live`, 'BATCH -h');
  assert.deepEqual(bob.lines.map((l) => l.text).filter((t) => t !== 'Disconnected'), ['old', 'new', 'from my phone', 'four', 'live']);
  assert.equal(bob.unread, 3);
});

test('channel passwords are remembered', () => {
  const { client, feed, take } = joined();
  client.input('/join #k wrong');
  feed(':s 475 me #k :Cannot join channel (+k)');
  client.input('/join #k');
  client.input('/join #k pass');
  assert.deepEqual(take(), ['JOIN #k wrong', 'JOIN #k', 'JOIN #k pass']);
  feed(':me!u@h JOIN #k', ':op!u@h MODE #c +lk 5 new');
  const again = () => {
    client.closed();
    client.opened();
    feed('CAP * LS :', ':s 001 me :Welcome');
    const joins = take().filter((line) => line.startsWith('JOIN'));
    feed(':me!u@h JOIN #c', ':me!u@h JOIN #k', ':op!u@h MODE #c -k *', ':s 324 me #k +ntk changed');
    return joins;
  };
  assert.deepEqual(again(), ['JOIN #c new', 'JOIN #k pass']);
  assert.deepEqual(again(), ['JOIN #c', 'JOIN #k changed']);
});

test('ignoring people', () => {
  const { client, feed } = joined();
  const channel = client.active;
  const texts = () => channel.lines.filter((l) => l.kind === 'message' && !l.hidden).map((l) => `${l.from}: ${l.text}`);
  feed(':alice!u@h PRIVMSG #c :before', ':vic!u@h PRIVMSG #c :hello');
  client.input('/ignore me');
  assert.equal(last(channel).text, 'You cannot ignore yourself');
  client.input('/ignore Alice');
  channel.unread = 0;
  feed(':alice!u@h PRIVMSG #c :me: look', ':alice!u@h PRIVMSG me :psst', ':alice!u@h NOTICE me :psst', ':alice!u@h INVITE me #x');
  assert.deepEqual(texts(), ['vic: hello']);
  assert.deepEqual([channel.unread, client.buffers.length], [0, 2]);

  // Another name does not help, but whoever has it next is not to blame.
  feed(':alice!u@h NICK carol', ':carol!u@h PRIVMSG #c :it is me');
  assert.deepEqual(texts(), ['vic: hello']);
  feed(':carol!u@h QUIT :bye', ':carol!u@h PRIVMSG #c :who?');
  assert.deepEqual(texts(), ['vic: hello', 'carol: who?']);
  assert.deepEqual([...client.ignored.values()], ['Alice']);

  client.input('/unignore alice');
  assert.deepEqual(texts().slice(0, 3), ['alice: before', 'vic: hello', 'alice: me: look']);
  client.input('/unignore alice');
  assert.equal(last(channel).text, 'alice is not ignored');
});

test('replies and reactions', () => {
  const { client, feed, take } = joined();
  const channel = client.active;
  client.caps.add('message-tags');
  feed('@msgid=1 :me!u@h PRIVMSG #c :first', '@msgid=2 :alice!u@h PRIVMSG #c :second');
  client.input('/react 👍');
  client.input('/react x;\\y ME');
  client.input('/react 👍 nobody');
  assert.equal(last(channel).kind, 'error');
  assert.deepEqual(take(), ['@+reply=2;+draft/react=👍 TAGMSG #c', '@+reply=1;+draft/react=x\\:\\\\y TAGMSG #c']);
  const shown = (id) => client.reactionsTo(channel, { msgid: id }).map((r) => `${r.emoji} ${r.nicks} ${r.own}`);
  const react = (id, nick, kind, emoji = '👍') => `@msgid=${id};+reply=2;+draft/${kind}=${emoji} :${nick}!u@h TAGMSG #c`;
  feed(react(3, 'me', 'react'), react(6, 'vic', 'unreact'), react(5, 'vic', 'react'), react(7, 'alice', 'react', '🎉'));
  assert.deepEqual(shown('2'), ['👍 me true', '🎉 alice false'], 'the latest counts, not the last to arrive');
  client.input('/react 👍');
  assert.deepEqual(take(), ['@+reply=2;+draft/unreact=👍 TAGMSG #c']);
  feed(':alice!u@h NICK carol');
  assert.deepEqual(shown('2')[1], '🎉 carol false');
  client.input('/ignore carol');
  assert.equal(shown('2').length, 1);
  assert.equal(channel.unread, 1, 'only the message');

  client.input('/reply me to myself');
  channel.replying = channel.lines.find((l) => l.msgid === '1');
  client.input('x'.repeat(600));
  client.input('next');
  const [own, long, more, next] = take();
  assert.equal(own, '@+reply=1 PRIVMSG #c :to myself');
  assert.ok(long.startsWith('@+reply=1 PRIVMSG #c :xxx'));
  assert.ok(more.startsWith('PRIVMSG #c :xxx') && next === 'PRIVMSG #c :next', 'only the first part answers');
  feed('@msgid=9;+draft/reply=1 :vic!u@h PRIVMSG #c :no name');
  assert.equal(last(channel).highlight, true, 'answers to us are like mentions');
  assert.equal(client.answered(channel, last(channel)).text, 'first');
  feed('@msgid=10;+reply=1;+draft/react=👍 :zed!u@h TAGMSG me');
  assert.equal(client.buffers.length, 2);
});

test('editing and deleting', () => {
  const { client, feed, take } = joined();
  const channel = client.active;
  const say = (id, nick, text, tags = '') => feed(`@msgid=${id}${tags} :${nick}!u@h PRIVMSG #c :${text}`);
  const shown = () => channel.lines.filter((l) => l.msgid).map((l) => l.text);
  client.caps.add('message-tags');
  say(1, 'me', 'frist');
  say(2, 'alice', 'helo');
  // From a server that does not check who edits, a new text is just a message.
  say(3, 'vic', 'mine', ';+draft/edit=2');
  assert.deepEqual(shown(), ['frist', 'helo', 'mine']);
  client.input('/edit x');
  client.input('/delete');
  assert.deepEqual(take(), []);

  client.caps.add('relayirc/edit').add('draft/message-redaction');
  client.input('/edit first');
  client.input('/delete');
  client.input('/delete alice');
  assert.deepEqual(take(), ['@+draft/edit=1 PRIVMSG #c :first', 'REDACT #c 1']);
  assert.equal(last(channel).kind, 'error', 'only operators delete what others wrote');
  feed(':op!u@h MODE #c +o me');
  client.input('/delete alice');
  assert.deepEqual(take(), ['REDACT #c 2']);

  const { unread } = channel;
  say(9, 'alice', 'hello, me', ';+draft/edit=2');
  say(8, 'alice', 'hullo', ';+draft/edit=2');
  say(10, 'alice', 'what?', ';+draft/edit=77');
  assert.deepEqual(shown(), ['frist', 'hello, me', 'mine'], 'the latest counts');
  assert.equal(channel.unread, unread);

  const [own, hers] = channel.lines.filter((l) => l.msgid);
  channel.editing = own;
  client.input('y'.repeat(600));
  assert.equal(channel.editing, own, 'too long');
  client.input('frist');
  assert.equal(channel.editing, null);
  channel.editing = own;
  client.input('//x');
  assert.deepEqual(take(), ['@+draft/edit=1 PRIVMSG #c :/x']);
  channel.editing = own;
  channel.replying = hers;
  feed(':op!u@h REDACT #c 1 :off topic', ':alice!u@h REDACT #c 2', ':alice!u@h REDACT #c 55', ':zed!u@h REDACT me 5');
  assert.deepEqual(shown(), ['Deleted by op: off topic', 'Deleted', 'mine']);
  assert.deepEqual([channel.editing, channel.replying], [null, null]);
  assert.ok(!client.canAnswer(channel, hers));
  say(12, 'alice', 'back', ';+draft/edit=2');
  assert.equal(shown()[1], 'Deleted');
  assert.equal(client.buffers.length, 2);

  // What happened while we were away.
  client.account = 'me';
  client.caps.add('draft/chathistory');
  client.loadOlder(channel);
  feed('BATCH +h chathistory #c', '@batch=h;msgid=20;relayirc/edited=22 :vic!u@h PRIVMSG #c :new',
    '@batch=h;msgid=22;+draft/edit=20 :vic!u@h PRIVMSG #c :new', '@batch=h;msgid=23 :vic!u@h REDACT #c 3', 'BATCH -h');
  assert.deepEqual(shown(), ['new', 'Deleted by op: off topic', 'Deleted', 'Deleted']);
  assert.equal(channel.lines[0].edited, 22);
  feed(':s CHATHISTORY TARGETS bob 2026-01-01T00:00:00.000Z', 'BATCH +h chathistory bob',
    '@batch=h;msgid=31 :bob!u@h REDACT me 30', '@draft/chathistory-end BATCH -h', 'BATCH +h chathistory bob', 'BATCH -h');
  assert.equal(client.find('bob'), undefined, 'nothing to see');
});

test('pages of nothing but reactions', () => {
  const { client, feed, take } = joined();
  const channel = client.active;
  for (const cap of ['message-tags', 'draft/chathistory']) client.caps.add(cap);
  client.account = 'me';
  feed('@msgid=9 :vic!u@h PRIVMSG #c :nine');
  client.loadOlder(channel);
  feed('BATCH +h chathistory #c', '@batch=h;msgid=7;+reply=5;+draft/react=👍 :vic!u@h TAGMSG #c', 'BATCH -h');
  client.loadOlder(channel);
  assert.deepEqual(take().map((l) => l.split(' ')[3]), ['msgid=9', 'msgid=7']);
  feed('BATCH +h chathistory #c', '@batch=h;msgid=5 :vic!u@h PRIVMSG #c :five', 'BATCH -h');
  assert.deepEqual(client.reactionsTo(channel, channel.lines[0]).map((r) => r.nicks), [['vic']]);
});

test('typing', () => {
  mock.timers.enable({ apis: ['Date'], now: 1e12 });
  const { client, feed, take } = joined();
  const channel = client.active;
  client.caps.add('message-tags');
  const type = (text) => { client.typing(channel, text); return take(); };
  const active = ['@+typing=active TAGMSG #c'];
  assert.deepEqual([type('/msg bob secret'), type(' '), type('h'), type('hi')], [[], [], active, []]);
  mock.timers.tick(3000);
  assert.deepEqual([type('hi t'), type(''), type('')], [active, ['@+typing=done TAGMSG #c'], []]);
  type('x');
  client.input('x');
  take();
  assert.deepEqual([type(''), type('y')], [[], active], 'sending ends it');
  client.input('/typing off');
  assert.deepEqual([type('yy'), type('yyy')], [['@+typing=done TAGMSG #c'], []]);

  const say = (nick, what) => feed(`@+typing=${what} :${nick}!u@h TAGMSG #c`);
  for (const nick of ['alice', 'vic', 'me', 'op']) say(nick, 'active');
  say('vic', 'done');
  feed(':op!u@h PRIVMSG #c :done');
  assert.deepEqual(client.whoTypes(channel), ['alice']);
  mock.timers.tick(6000);
  assert.deepEqual(client.whoTypes(channel), []);
  mock.timers.reset();
});

test('what is worth a notification', () => {
  const { client, feed } = joined();
  const alerts = [];
  client.onAlert = (buffer, line) => alerts.push(`${buffer.name} ${line.text}`);
  client.input('/ignore vic');
  feed(':alice!u@h PRIVMSG #c :hello', ':alice!u@h PRIVMSG #c :hello me', ':alice!u@h PRIVMSG me :psst',
    ':vic!u@h PRIVMSG #c :me!', ':me!u@h PRIVMSG alice :yes');
  assert.deepEqual(alerts, ['#c hello me', 'alice psst']);
});

test('hearing about people', () => {
  const { client, feed, take } = joined();
  const channel = client.active;
  const shown = () => channel.lines.splice(0).map((l) => l.text);
  shown();
  client.input('/monitor bob');
  feed(':s 005 me MONITOR=100 :are supported');
  client.input('/monitor Bob');
  feed(':s 731 me :Bob', ':s 730 me :bob!u@h,other!u@h', ':s 730 me :bob!u@h');
  client.input('/monitor');
  feed(':s 731 me :bob', ':op!u@h INVITE bob #c');
  assert.deepEqual(shown(), ['This server does not offer that', 'You will be told when Bob comes and goes',
    'bob is online', 'You are told about Bob (online)', 'bob is offline', 'op invited bob']);
  assert.deepEqual(take(), ['MONITOR + Bob']);
  feed(':s 376 me :End');
  client.input('/unmonitor bob');
  client.input('/setname A B');
  assert.deepEqual(take(), ['MONITOR + Bob', 'MONITOR - bob', 'SETNAME :A B']);
});

test('searching', () => {
  const { client, feed, take } = joined();
  const channel = client.active;
  const found = () => client.results.map(({ name, line }) => `${name} ${line.from} ${line.text}`);
  const at = (minute) => `time=2026-01-01T00:0${minute}:00.000Z`;
  feed(`@msgid=1;${at(1)} :alice!u@h PRIVMSG #c :Lunch here`, `@msgid=2;${at(2)} :vic!u@h PRIVMSG #c :lunch, or not`,
    `@msgid=3;${at(3)} :alice!u@h PRIVMSG me :private lunch`);
  client.startSearch('LUNCH');
  assert.deepEqual(found(), ['alice alice private lunch', '#c vic lunch, or not', '#c alice Lunch here']);
  client.input('/search from:alice he lu');
  assert.deepEqual(found(), ['#c alice Lunch here']);
  assert.deepEqual([take(), client.search.waiting], [[], false], 'only what is here');
  client.input('/search');
  assert.equal(last(channel).kind, 'error');

  client.account = 'me';
  client.caps.add('soju.im/search');
  client.ignore('vic', true);
  client.input('/search from:bob a;b c');
  client.input('/search lunch');
  assert.deepEqual(take(), ['SEARCH in=#c;from=bob;text=a\\:b\\sc;limit=100', 'SEARCH in=#c;text=lunch;limit=100']);
  const first = client.search;
  feed('BATCH +s soju.im/search', `@batch=s;msgid=9;${at(1)} :bob!u@h PRIVMSG #c :a;b c`, 'BATCH -s');
  assert.equal(client.search.waiting, true, 'that was the answer to the one before');
  feed('BATCH +t soju.im/search', `@batch=t;msgid=1;${at(1)} :alice!u@h PRIVMSG #c :Lunch here`,
    `@batch=t;msgid=2;${at(2)} :vic!u@h PRIVMSG #c :lunch, or not`,
    `@batch=t;msgid=0;${at(0)} :me!u@h PRIVMSG #c :early lunch`, 'BATCH -t');
  assert.equal(client.search, first);
  assert.deepEqual(found(), ['#c alice Lunch here', '#c me early lunch']);
  assert.equal(channel.lines.filter((l) => l.msgid).length, 2, 'nothing was added to the conversation');

  client.startSearch('lunch');
  feed(':s FAIL SEARCH INTERNAL_ERROR * :Wait a moment');
  assert.deepEqual([client.search.waiting, client.search.problem], [false, 'Wait a moment']);
  client.startSearch('lunch');
  client.closed();
  assert.equal(client.search.problem, 'Disconnected');
});

test('formatting', () => {
  // The same as in format.rs.
  const shown = (text) => read(text).spans.map(({ from, to, style }) => {
    const names = Object.entries(style).filter(([, value]) => value !== undefined && value !== false);
    return `${read(text).text.slice(from, to)}: ${names.map(([name, value]) => (value === true ? name : name + value)).sort()}`;
  });
  for (const [typed, text, spans] of [
    ['a **b c** d', 'a b c d', ['b c: bold']],
    ['*a* ~~b~~ `*c*`', 'a b *c*', ['a: italic', 'b: struck', '*c*: code']],
    ['***x***', 'x', ['x: bold,italic']],
    ['**a *b* c**', 'a b c', ['a : bold', 'b: bold,italic', ' c: bold']],
    ['||it was 5||!', 'it was 5!', ['it was 5: back1,front1,spoiler']],
    ['2*3*4 5 * 6 * 7 a||b||c **kwargs, *args', '2*3*4 5 * 6 * 7 a||b||c **kwargs, *args', []],
    ['https://a.b/*c* \\*d\\* ** x', 'https://a.b/*c* *d* ** x', []],
    ['**é** "*ü*"', 'é "ü"', ['é: bold', 'ü: italic']],
  ]) {
    assert.equal(read(write(typed)).text, text);
    assert.deepEqual(shown(write(typed)), spans, typed);
  }
  assert.deepEqual(shown('\x034,12a\x035b\x03c\x02d\x0fe'), ['a: back12,front4', 'b: back12,front5', 'd: bold']);
  assert.deepEqual(shown(coloured('Red', ',5')), [',5: front4']);
  assert.throws(() => coloured('reddish', 'x'));
  assert.equal(unfinished('\x02a\x034,12b'), '\x02\x0304,12');
  for (const typed of ['a **b** ||c d||', '***x***', 'plain *', '`a`']) assert.equal(marked(read(write(typed))), typed);
  assert.equal(marked(read('\x02a\x02b')), 'ab', 'cannot be typed');
  assert.equal(veiled(read(write('He ||dies||.'))), 'He ▒▒▒.');

  const { client, feed, take } = joined();
  const channel = client.active;
  client.input(`**${'word '.repeat(150)}end**`);
  const sent = take().map((l) => l.slice('PRIVMSG #c :'.length));
  assert.ok(sent.length === 2 && sent.every((l) => l.startsWith('\x02')), 'bold in both');
  assert.deepEqual(read(sent[1]).spans[0].style, { bold: true });
  client.input('/color red so **angry**');
  assert.deepEqual(take(), ['PRIVMSG #c :\x0304so \x02angry\x02']);
  feed(':vic!u@h PRIVMSG #c :\x02hi\x02 \x1b[1mme');
  assert.deepEqual([last(channel).text, last(channel).spans.length], ['hi [1mme', 1]);
  feed(':vic!u@h TOPIC #c :\x02loud');
  assert.deepEqual(last(channel).spans, []);
});

test('where new messages begin', () => {
  const { client, feed } = joined();
  const channel = client.active;
  const say = (text, time = '2026-01-01T00:05:00.000Z') => feed(`@msgid=${text};time=${time} :vic!u@h PRIVMSG #c :${text}`);
  client.watching = () => true;
  say('1');
  assert.equal(channel.firstNew, null, 'we are looking');
  client.seen();
  client.watching = () => false;
  feed(':me!u@h PRIVMSG #c :own', ':vic!u@h JOIN #c');
  say('2');
  say('3');
  assert.equal(channel.firstNew.text, '2');
  client.seen();
  assert.equal(channel.firstNew.text, '2', 'it stays while we read');
  say('4');
  assert.equal(channel.firstNew.text, '4');
  client.seen();
  client.show(client.server);
  assert.equal(channel.firstNew, null);
  say('6');
  client.show(channel);
  client.input('answer');
  assert.equal(channel.firstNew, null);
});

test('what alerts the user', () => {
  assert.ok(contains('The Deploy-failed!', 'deploy') && contains('we use C++.', 'c++') && contains('É: a big  no', 'é'));
  assert.ok(!contains('redeployed', 'deploy') && !contains('a big no', 'big n'));

  const { client, feed } = joined();
  const channel = client.active;
  const alerts = [];
  client.onAlert = (buffer, line) => alerts.push(`${buffer.name} ${line.text}`);
  client.show(client.server);
  client.input('/alert');
  assert.equal(last(client.server).text, 'You are alerted to your name only');
  client.input('/alert Big release');
  client.input('/alert big RELEASE');
  assert.equal(last(client.server).text, "'big RELEASE' is already on the list");
  feed(':vic!u@h PRIVMSG #c :the \x02big\x02 release, finally', ':vic!u@h NOTICE #c :big release', ':me!u@h PRIVMSG #c :big release');
  assert.deepEqual(alerts.splice(0), ['#c the big release, finally']);
  assert.ok(channel.highlight);

  client.input('/mute #C');
  assert.equal(channel.highlight, false);
  client.input('/mute #c');
  assert.equal(last(client.server).text, '#c is already muted');
  feed(':vic!u@h PRIVMSG #c :me: big release');
  assert.deepEqual([alerts.length, channel.highlight, channel.unread], [0, false, 3]);
  assert.ok(last(channel).highlight, 'still marked for those who look');
  client.input('/mute');
  assert.equal(last(client.server).text, 'Muted: #C');
  client.show(channel);
  client.input('/unmute');
  client.input('/unalert BIG release');
  feed(':vic!u@h PRIVMSG #c :big release', ':vic!u@h PRIVMSG #c :me?');
  assert.deepEqual(alerts.splice(0), ['#c me?']);

  feed(':vic!u@h PRIVMSG me :psst');
  client.input('/mute vic');
  feed(':vic!u@h NICK vicky', ':vicky!u@h PRIVMSG me :again');
  assert.deepEqual([alerts.length, client.muted.has('vic'), client.muted.has('vicky')], [1, false, true]);
});

test('who came and went, in short', () => {
  const { client, feed } = joined();
  const channel = client.active;
  // The same as in presence.rs.
  for (const [changes, expected] of [
    ['+a +b +c', 'a, b and c joined'],
    ['+a -vic +b', 'a and b joined; vic left'],
    ['+a -a +b -B', 'a and b joined and left'],
    ['-vic +vic', 'vic left and came back'],
    ['vic>x x>y -alice alice2>z', 'alice left; vic is now y and alice2 is now z'],
    ['+a a>b', 'b joined'],
    ['-vic alice>vic', 'vic left; alice is now vic'],
    ['vic>x x>vic', 'vic changed names and back'],
    ['+a +b +c +d +e', 'a, b, c, d and e joined'],
    ['+a +b +c +d +e +f', 'a, b, c, d and 2 others joined'],
  ]) {
    assert.equal(summary(changes.split(' ').map((change) => {
      const [nick, to] = change.split('>');
      if (to) return { kind: 'rename', nick, to };
      return { kind: change[0] === '+' ? 'join' : 'leave', nick: change.slice(1) };
    })), expected, changes);
  }
  assert.equal(channel.lines[0].presence, null, 'our own');
  feed(':x!u@h JOIN #c', ':x!u@h NICK y', ':y!u@h PART #c', ':vic!u@h QUIT', ':op!u@h TOPIC #c :t');
  assert.deepEqual(channel.lines.slice(-5).map((l) => l.presence?.kind), ['join', 'rename', 'leave', 'leave', undefined]);
});

test('messages of several lines', () => {
  const { client, feed, take } = start();
  client.opened();
  feed('CAP * LS * :batch message-tags echo-message', 'CAP * LS :relayirc/edit draft/multiline=max-bytes=600,max-lines=4',
    'CAP * ACK :batch message-tags echo-message relayirc/edit draft/multiline', ':s 001 me :Welcome', ':me!u@h JOIN #c');
  take();
  const channel = client.active;
  feed('@msgid=1;+reply=0 :vic!u@h BATCH +a draft/multiline #c', '@batch=a :vic!u@h PRIVMSG #c :one \x02me',
    '@batch=a :vic!u@h PRIVMSG #c :', '@batch=a :vic!u@h PRIVMSG #c :tw', '@batch=a;draft/multiline-concat :vic!u@h PRIVMSG #c :o', ':vic!u@h BATCH -a');
  assert.deepEqual([last(channel).text, last(channel).msgid, last(channel).from], ['one me\n\ntwo', '1', 'vic']);
  assert.ok(last(channel).highlight);
  assert.equal(veiled(last(channel)), 'one me  two');

  client.input('\n  a\n\n**b**\n ');
  assert.deepEqual(take(), ['BATCH +m1 draft/multiline #c', '@batch=m1 PRIVMSG #c :  a', '@batch=m1 PRIVMSG #c :',
    '@batch=m1 PRIVMSG #c :\x02b\x02', 'BATCH -m1']);
  client.input('x'.repeat(500));
  assert.deepEqual(take().map((l) => l.split(' ')[0]), ['BATCH', '@batch=m2', '@batch=m2;draft/multiline-concat', 'BATCH']);
  assert.equal(client.input('1\n2\n3\n4\n5'), false);
  assert.equal(client.input('x'.repeat(601)), false);
  assert.match(last(channel).text, /600 bytes/);
  client.input('/me waves\nslowly');
  assert.deepEqual(take(), ['PRIVMSG #c :\x01ACTION waves slowly\x01']);

  feed('@msgid=2 :me!u@h PRIVMSG #c :short');
  channel.editing = last(channel);
  client.input('now\nlong');
  assert.deepEqual(take()[0], '@+draft/edit=2 BATCH +m3 draft/multiline #c');
  feed('@msgid=3;+draft/edit=2 :me!u@h BATCH +b draft/multiline #c', '@batch=b :me!u@h PRIVMSG #c :now',
    '@batch=b :me!u@h PRIVMSG #c :long', ':me!u@h BATCH -b');
  assert.deepEqual([last(channel).text, last(channel).edited > 0], ['now\nlong', true]);

  // Without the capability, each is a message.
  const old = joined();
  old.client.input('a\n\nb');
  assert.deepEqual(old.take(), ['PRIVMSG #c :a', 'PRIVMSG #c :b']);
});

test('lists of bans and exceptions', () => {
  const { client, feed } = joined();
  const channel = client.active;
  feed(':s 348 me #c bob!*@* op!u@h 1797235942');
  assert.equal(last(channel).text, 'bob!*@* is exempt from bans (set by op)');
  const before = channel.lines.length;
  feed(':s 349 me #c :End');
  assert.equal(channel.lines.length, before);
  feed(':s 347 me #c :End');
  assert.equal(last(channel).text, 'This list of #c is empty');
});

test('sharing images', async () => {
  const { client, feed, take } = joined();
  assert.ok(!client.canShare);
  feed(':s 005 me relayirc/IMAGES=5000000 :are supported by this server');
  assert.ok(!client.canShare, 'not without an account');
  feed(':s 900 me me!u@h me :You are now logged in as me');
  assert.ok(client.canShare);
  const permits = [client.permit(), client.permit(), client.permit()];
  assert.deepEqual(take(), ['UPLOAD', 'UPLOAD', 'UPLOAD']);
  feed(':s UPLOAD abc', ':s FAIL UPLOAD TRY_AGAIN :Wait');
  assert.equal(await permits[0], 'abc');
  await assert.rejects(permits[1], /Wait/);
  client.closed();
  await assert.rejects(permits[2], /Disconnected/);
});

test('only images of our own server are shown', () => {
  const base = 'https://a.b/chat/images/';
  const own = `${base}${'0123456789abcdef'.repeat(2)}`;
  assert.deepEqual(images(`see ${own}, ${own} and (${own}).`, base), [own]);
  for (const other of [`${base}../x`, `${own}0`, `${own}?x`, own.replace('a.b', 'evil.example')]) {
    assert.deepEqual(images(other, base), [], other);
  }
});

test('what is behind links', async () => {
  const { client, feed, take } = joined();
  const [channel, query] = [client.active, client.open('bob')];
  feed(':s 005 me relayirc/PREVIEWS :are supported by this server');
  assert.ok(!client.canPreview(channel), 'not without an account');
  feed(':s 900 me me!u@h me :You are now logged in as me');
  assert.ok(client.canPreview(channel) && !client.canPreview(query));
  const pages = ['http://a/', 'http://b/', 'http://a/', 'http://c/', 'http://d/'].map((url) => client.preview(url));
  assert.equal(await client.preview(`http://a/${'x'.repeat(400)}`), null);
  assert.deepEqual(take(), ['PREVIEW link http://a/'], 'one at a time');
  feed(':s PREVIEW link HOST a', ':s PREVIEW link TITLE :An \u202eA', ':s PREVIEW link END');
  assert.deepEqual(await pages[0], { host: 'a', title: 'An A' });
  assert.equal(pages[2], pages[0]);
  feed(':s PREVIEW link END');
  assert.equal(await pages[1], null);
  feed(':s FAIL PREVIEW ACCOUNT_REQUIRED * :No');
  assert.equal(await pages[3], null);
  assert.deepEqual(take(), ['PREVIEW link http://b/', 'PREVIEW link http://c/', 'PREVIEW link http://d/']);
  client.closed();
  assert.equal(await pages[4], null);
  assert.ok(!client.previews.has('http://d/'), 'to be asked again');
});
