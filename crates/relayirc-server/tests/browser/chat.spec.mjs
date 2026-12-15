import { expect, test } from './relay.mjs';

test('people can talk', async ({ visitor }) => {
  const [alice, bob] = [await visitor(), await visitor()];
  await alice.join('alice');
  await bob.join('bob');
  await alice.say('hello bob');
  await bob.sees('hello bob');
  await expect(alice.log.locator('.message')).toHaveCount(1);

  await alice.line.fill('bo');
  await alice.line.press('Tab');
  await expect(alice.line).toHaveValue('bob: ');
  await bob.say('/msg alice psst');
  await expect(alice.conversation('bob')).toContainText('1');
  await expect(alice.page).toHaveTitle(/^\(1\) /);
  await alice.conversation('bob').click();
  await alice.sees('psst');
  await expect(alice.line).toHaveValue('');
  await alice.conversation('#lobby').click();
  await expect(alice.line).toHaveValue('bob: ');
});

test('messages cannot contain anything but text', async ({ visitor }) => {
  const [alice, mallory] = [await visitor(), await visitor()];
  await alice.join('alice');
  await mallory.join('mallory');
  const text = '<img src=x onerror=alert(1)> <script>x</script> javascript:alert(1) https://example.org/a_(b).';
  await mallory.say(text);
  await alice.sees(text);
  await expect(alice.log.locator('img, script')).toHaveCount(0);
  const link = alice.log.getByRole('link');
  await expect(link).toHaveCount(1);
  await expect(link).toHaveAttribute('href', 'https://example.org/a_(b)');
  await expect(link).toHaveAttribute('rel', /noopener/);
});

test('accounts', async ({ visitor }) => {
  const alice = await visitor();
  await alice.join('alice');
  await alice.say('/register first password');
  await alice.sees('Account alice created');
  await alice.line.press('ArrowUp');
  await expect(alice.line).toHaveValue('');

  await alice.say('/passwd wrong password');
  await alice.sees('not your current password');
  await alice.say('/passwd first password');
  await alice.sees('Now enter /passwd with your new password');
  await alice.say('/passwd second password');
  await alice.sees('Password changed');

  const problem = alice.page.getByRole('alert');
  await alice.enter('alice', { password: 'first password' });
  await expect(problem).toHaveText('Wrong nickname or password');
  await alice.enter('alice', { password: 'second password' });
  await alice.sees('alice joined');
  const stored = await alice.page.evaluate(() => JSON.stringify(localStorage));
  expect(stored).toContain('alice');
  expect(stored).not.toContain('password');
});

test('an account on two devices', async ({ visitor }) => {
  const [laptop, phone, bob] = [await visitor(), await visitor(), await visitor()];
  await laptop.join('alice');
  await laptop.say('/register password');
  await laptop.sees('Account alice created');
  await bob.join('bob');
  await laptop.say('said before');
  await bob.sees('said before');

  await phone.join('alice', { password: 'password', channels: '#lobby #phone' });
  await laptop.conversation('#phone').click();
  await laptop.conversation('#lobby').click();
  await phone.conversation('#lobby').click();
  await phone.sees('said before');
  await expect(bob.page.locator('#member-list li')).toHaveCount(2);

  await phone.say('from the phone');
  await laptop.sees('from the phone');
  await laptop.say('/msg bob privately');
  await phone.conversation('bob').click();
  await phone.sees('privately');
  await laptop.conversation('#phone').click();
  await laptop.say('/part');
  await expect(phone.conversation('#phone')).toHaveCount(0);

  await phone.page.close();
  await bob.say('still there?');
  await laptop.conversation('#lobby').click();
  await laptop.sees('still there?');
  await expect(bob.log).not.toContainText('alice quit');
});

test('clicks count while messages arrive', async ({ visitor }) => {
  const [alice, bob] = [await visitor(), await visitor()];
  await alice.join('alice', { channels: '#lobby #other' });
  await bob.join('bob', { channels: '#lobby #other' });
  await bob.conversation('#lobby').click();
  const press = async (button, meanwhile) => {
    await button.hover();
    await alice.page.mouse.down();
    await meanwhile();
    await alice.page.mouse.up();
  };

  await alice.conversation('#other').click();
  await press(alice.conversation('#lobby'), async () => {
    await bob.say('news');
    await expect(alice.page.getByLabel('1 unread')).toBeVisible();
  });
  await expect(alice.page.locator('#name')).toHaveText('#lobby');

  const members = alice.page.locator('#member-list li');
  await press(members.getByRole('button', { name: 'bob' }), async () => {
    await (await visitor()).join('zoe');
    await expect(members).toHaveCount(3);
  });
  await expect(alice.page.locator('#name')).toHaveText('bob');
});

test('replies and reactions', async ({ visitor }) => {
  const [alice, bob] = [await visitor(), await visitor()];
  await alice.join('alice');
  await alice.say('/register password');
  await alice.sees('Account alice created');
  await bob.join('bob');
  await alice.say('lunch?');
  await bob.sees('lunch?');
  const lunch = (user) => user.log.locator('.row', { has: user.page.getByText('lunch?', { exact: true }) });

  await lunch(bob).locator('.text').click();
  await bob.page.getByRole('button', { name: 'React with 👍' }).click();
  const chip = (user) => lunch(user).getByRole('button', { name: '👍 from bob' });
  await expect(chip(alice)).toHaveText('👍 1');
  await expect(chip(bob)).toHaveAttribute('aria-pressed', 'true');

  await lunch(bob).locator('.text').click();
  await bob.page.getByRole('button', { name: 'Reply', exact: true }).click();
  await expect(bob.page.getByText('Replying to alice: lunch?')).toBeVisible();
  await bob.say('in ten minutes');
  await expect(bob.page.getByText('Replying to')).toBeHidden();
  await expect(alice.log.getByRole('button', { name: '↩ alice: lunch?' })).toBeVisible();

  await alice.join('alice', { password: 'password' });
  await expect(chip(alice)).toHaveText('👍 1');
  await expect(alice.log.getByRole('button', { name: '↩ alice: lunch?' })).toBeVisible();
  await chip(bob).click();
  await expect(chip(alice)).toHaveCount(0);
});

test('editing and deleting', async ({ visitor }) => {
  const [alice, bob] = [await visitor(), await visitor()];
  await alice.join('alice');
  await bob.join('bob');
  const row = (user, text) => user.log.locator('.row', { has: user.page.getByText(text, { exact: true }) });
  const tool = (user, name) => user.page.getByRole('toolbar').getByRole('button', { name, exact: true });
  await bob.say('see you tomorow');
  await bob.say('second');
  await row(alice, 'second').waitFor();

  await bob.line.fill('not finished');
  await row(bob, 'see you tomorow').locator('.text').click();
  await tool(bob, 'Edit').click();
  await expect(bob.line).toHaveValue('see you tomorow');
  await bob.line.press('Escape');
  await expect(bob.line).toHaveValue('not finished');
  await row(bob, 'see you tomorow').locator('.text').click();
  await tool(bob, 'Edit').click();
  await bob.say('see you tomorrow');
  await expect(bob.line).toHaveValue('not finished');
  for (const user of [alice, bob]) {
    await expect(user.log.locator('.message')).toHaveText([/see you tomorrow \(edited\)$/, /second$/]);
  }

  // Alice was here first, and is an operator.
  await row(bob, 'second').locator('.text').click();
  await expect(tool(bob, 'Delete')).toBeVisible();
  await row(alice, 'second').locator('.text').click();
  await expect(tool(alice, 'Edit')).toBeHidden();
  alice.page.once('dialog', (dialog) => dialog.dismiss());
  await tool(alice, 'Delete').click();
  await expect(row(bob, 'second')).toBeVisible();
  await row(alice, 'second').locator('.text').click();
  alice.page.once('dialog', (dialog) => dialog.accept());
  await tool(alice, 'Delete').click();
  for (const user of [alice, bob]) await expect(row(user, 'Deleted by alice')).toBeVisible();
  await expect(bob.log).not.toContainText('second');
});

test('searching', async ({ visitor, relay }) => {
  const alice = await visitor();
  await alice.join('alice');
  await alice.say('/register password');
  await alice.sees('Account alice created');
  await relay.tell('bob', '#lobby', ['the needle', ...Array.from({ length: 180 }, (_, i) => `hay ${i}`)]);
  await alice.sees('hay 179');
  await alice.join('alice', { password: 'password' });
  await alice.sees('hay 179');
  await expect(alice.log).not.toContainText('the needle');

  await alice.page.getByRole('button', { name: 'Search', exact: true }).click();
  await alice.page.getByLabel('Search for').fill('NEEDLE from:bob');
  await alice.page.getByRole('button', { name: 'Find' }).click();
  await expect(alice.page.getByText('1 message in #lobby')).toBeVisible();
  // It has to be loaded first.
  await alice.page.getByRole('list', { name: 'Search results' }).getByRole('button', { name: 'the needle' }).click();
  await expect(alice.log.getByText('the needle')).toBeInViewport();
  await alice.page.getByRole('button', { name: 'Close search' }).click();
  await expect(alice.page.getByRole('list', { name: 'Search results' })).toBeHidden();
  await expect(alice.log.getByText('the needle')).toBeInViewport();

  await alice.page.waitForTimeout(1000);
  await alice.say('/search nothing like it');
  await expect(alice.page.getByText('No messages in #lobby')).toBeVisible();
});

test('formatting, and where new messages begin', async ({ visitor, relay }) => {
  const [alice, bob] = [await visitor(), await visitor()];
  await alice.join('alice', { channels: '#lobby #other' });
  await alice.conversation('#lobby').click();
  await bob.join('bob');
  await bob.say('**look**: the ||gardener https://example.com/ did it||');
  const message = alice.log.locator('.message .text');
  await expect(message.locator('.bold')).toHaveText('look');
  await expect(message).not.toContainText('gardener');
  await expect(alice.log.getByText('New messages', { exact: true })).toHaveCount(0);
  await message.getByRole('button', { name: 'Show the spoiler' }).click();
  await expect(message).toHaveText('look: the gardener https://example.com/ did it');
  await expect(message.getByRole('link')).toBeVisible();

  await bob.line.fill('so');
  await bob.line.selectText();
  await bob.line.press('Control+b');
  await expect(bob.line).toHaveValue('**so**');
  await bob.line.press('Enter');
  await bob.log.locator('.row', { has: bob.page.getByText('so', { exact: true }) }).locator('.text').click();
  await bob.page.getByRole('button', { name: 'Edit', exact: true }).click();
  await expect(bob.line).toHaveValue('**so**');

  await alice.conversation('#other').click();
  await relay.tell('carol', '#lobby', Array.from({ length: 90 }, (_, i) => `line ${i}`));
  await expect(alice.conversation('#lobby')).toContainText('90');
  await alice.conversation('#lobby').click();
  const border = alice.log.getByText('New messages', { exact: true });
  await expect(border).toBeInViewport();
  await expect(alice.log.getByText('line 0', { exact: true })).toBeInViewport();
  await expect(alice.log.getByText('line 89', { exact: true })).not.toBeInViewport();
  await alice.page.getByRole('button', { name: 'New messages ↓' }).click();
  await expect(alice.log.getByText('line 89', { exact: true })).toBeInViewport();
  await alice.say('read it');
  await expect(border).toHaveCount(0);
});

test('typing, and notifications', async ({ visitor }) => {
  const [alice, bob] = [await visitor(), await visitor()];
  // Browsers without a screen show none, so this stands in for them.
  await alice.page.addInitScript(() => {
    globalThis.shown = [];
    globalThis.Notification = class {
      static permission = 'default';
      static async requestPermission() { this.permission = 'granted'; return 'granted'; }
      constructor(title, { body }) { globalThis.shown.push(`${title}: ${body}`); }
    };
    document.hasFocus = () => false;
  });
  await alice.join('alice');
  await bob.join('bob');
  await bob.say('alice: one');
  await alice.sees('alice: one');
  await alice.page.getByRole('button', { name: 'Notifications: off' }).click();
  await expect(alice.page.getByRole('button', { name: 'Notifications: on' })).toBeVisible();

  await bob.line.pressSequentially('al');
  await expect(alice.page.getByText('bob is typing…')).toBeVisible();
  await bob.say('alice: two');
  await alice.sees('alice: two');
  await expect(alice.page.getByText('bob is typing…')).toBeHidden();
  await bob.say('three');
  await alice.sees('three');
  expect(await alice.page.evaluate(() => globalThis.shown)).toEqual(['bob in #lobby: alice: two']);
});

test('what is typed before the page has loaded is kept', async ({ visitor, relay }) => {
  const alice = await visitor();
  const { page } = alice;
  let release;
  const held = new Promise((resolve) => { release = resolve; });
  await page.route('**/app.js', async (route) => { await held; await route.continue(); });
  await page.goto(`http://localhost:${relay.port}/`, { waitUntil: 'commit' });
  await page.getByLabel('Nickname').fill('alice');
  await page.getByLabel('Channels').fill('#slow');
  const pressed = page.getByRole('button', { name: 'Connect' }).click();
  await page.waitForTimeout(200);
  release();
  await pressed;
  await alice.sees('alice joined');
  await expect(alice.conversation('#slow')).toBeVisible();
});

test('messages of several lines, also in the history', async ({ visitor, relay }) => {
  const [alice, bob] = [await visitor(), await visitor()];
  await alice.join('alice');
  await alice.say('/register password');
  await alice.sees('Account alice created');
  await bob.join('bob');
  const height = async () => (await alice.line.boundingBox()).height;
  const before = await height();
  await alice.line.pressSequentially('first');
  await alice.line.press('Shift+Enter');
  await alice.line.pressSequentially('second');
  expect(await height()).toBeGreaterThan(before + 10);
  // Into the first line, not to what was typed before.
  await alice.line.press('ArrowUp');
  await expect(alice.line).toHaveValue('first\nsecond');
  await alice.line.press('Enter');
  await expect(alice.line).toHaveValue('');
  expect(await height()).toBe(before);
  await expect.poll(() => bob.messages()).toEqual(['first\nsecond']);

  await alice.log.locator('.message .text').click();
  await alice.page.getByRole('button', { name: 'Edit', exact: true }).click();
  await expect(alice.line).toHaveValue('first\nsecond');
  await alice.say('first\nsecond\nthird');
  await expect.poll(() => bob.messages()).toEqual(['first\nsecond\nthird']);

  const long = Array.from({ length: 30 }, (_, i) => `${i}`).join('\n');
  await alice.say(long);
  await alice.sees('A message can have 24 lines');
  await expect(alice.line).toHaveValue(long);

  await alice.join('alice', { password: 'password' });
  await expect.poll(() => alice.messages()).toContain('first\nsecond\nthird');
  await relay.tell('carol', '#lobby', ['x']);
  await alice.sees('carol');
});

test('ignored people stay hidden, also after a reload', async ({ visitor, relay }) => {
  const alice = await visitor();
  await alice.join('alice');
  await relay.tell('mallory', '#lobby', ['spam 1']);
  await alice.sees('spam 1');
  await alice.say('/ignore mallory');
  await expect.poll(() => alice.messages()).not.toContain('spam 1');
  await alice.join('alice');
  await relay.tell('mallory', '#lobby', ['spam 2']);
  await relay.tell('bob', '#lobby', ['hello']);
  await alice.sees('hello');
  await expect(alice.log.getByText('spam 2')).toHaveCount(0);
  await alice.say('/unignore mallory');
  await alice.sees('spam 2');
});

test('words to be alerted to, and muted conversations, also after a reload', async ({ visitor, relay }) => {
  const alice = await visitor();
  await alice.join('alice', { channels: '#lobby #other' });
  await alice.say('/alert release');
  await alice.sees("You will be alerted to 'release'");
  await alice.conversation('#lobby').click();
  await alice.page.getByRole('button', { name: 'Mute #lobby' }).click();
  await expect(alice.page.getByRole('button', { name: 'Mute #lobby' })).toHaveAttribute('aria-pressed', 'true');

  await alice.enter('alice', { channels: '#lobby #other' });
  await expect(alice.conversation('#other')).toBeVisible();
  await alice.conversation('RelayIRC').click();
  await expect(alice.page.getByRole('button', { name: /^Mute/ })).toHaveCount(0);
  await relay.tell('bob', '#lobby', ['alice: the release']);
  await expect(alice.conversation('#lobby')).toContainText('1');
  await expect(alice.page).toHaveTitle('RelayIRC – RelayIRC');
  await relay.tell('carol', '#other', ['a Release!']);
  await expect(alice.conversation('#other')).toContainText('1');
  await expect(alice.page).toHaveTitle('(1) RelayIRC – RelayIRC');
});

test('coming and going is summed up', async ({ visitor, relay }) => {
  const alice = await visitor();
  await alice.join('alice');
  await relay.tell('bob', '#lobby', ['hello']);
  await alice.sees('bob quit');
  // Too few to sum up: alice and bob joined, and bob quit.
  await expect(alice.log.locator('.event')).toHaveCount(3);
  await relay.tell('carol', '#lobby', []);
  await relay.tell('dave', '#lobby', []);
  const fold = alice.log.getByRole('button', { name: 'carol and dave joined and left; bob left' });
  await expect(fold).toBeVisible();
  await expect(alice.log.getByText('carol joined')).toHaveCount(0);
  await fold.click();
  await alice.sees('carol joined');
  await relay.tell('erin', '#lobby', []);
  await alice.sees('erin joined');
  await alice.log.locator('.fold button').click();
  await expect(alice.log.getByText('carol joined')).toHaveCount(0);
  await expect(alice.log.locator('.fold button')).toContainText('carol, dave and erin');
});

test('private messages for someone who is offline', async ({ visitor }) => {
  const [alice, bob] = [await visitor(), await visitor()];
  for (const [user, nick] of [[alice, 'alice'], [bob, 'bob']]) {
    await user.join(nick);
    await user.say('/register password');
    await user.sees(`Account ${nick} created`);
    await user.say('/history on');
    await user.sees('stored for 1d');
  }
  await bob.page.close();
  await alice.sees('bob quit');
  await alice.say('/msg bob read this later');
  await alice.conversation('bob').click();
  await alice.sees('Offline. Your message is stored');

  const again = await visitor();
  await again.join('bob', { password: 'password' });
  await expect(again.conversation('alice')).toContainText('1');
  await again.conversation('alice').click();
  await again.sees('read this later');
  await again.say('got it');
  await alice.sees('got it');

  // Nothing is left to be found once one of them turns it off.
  await alice.say('/history off');
  await alice.sees('not stored');
  await again.join('bob', { password: 'password' });
  await expect(again.conversation('alice')).toHaveCount(0);
});

test('the page comes back after the server does', async ({ visitor, relay }) => {
  const [alice, bob] = [await visitor(), await visitor()];
  await alice.join('alice');
  await alice.say('/register password');
  await alice.sees('Account alice created');
  await bob.join('bob');
  await relay.stop();
  await expect(alice.page.getByText(/Trying again/)).toBeVisible();
  await relay.start();
  for (const user of [alice, bob]) {
    await expect(user.page.locator('#link')).toBeHidden({ timeout: 20_000 });
    await expect(user.page.locator('#member-list li')).toHaveCount(2, { timeout: 20_000 });
  }
  await bob.say('still here');
  await alice.sees('still here');
});

test('earlier messages', async ({ visitor, relay }) => {
  const alice = await visitor();
  await alice.join('alice');
  await alice.say('/register password');
  await alice.sees('Account alice created');
  const all = Array.from({ length: 120 }, (_, n) => `message ${n}`);
  await relay.tell('bob', '#lobby', all);
  await alice.sees('message 119');

  await alice.join('alice', { password: 'password' });
  await expect.poll(() => alice.messages()).toEqual(all.slice(-50));
  await expect(alice.log.getByText('message 119')).toBeInViewport();

  // What is being read stays in place while older messages appear above. In one
  // step, since they may arrive at any time after scrolling.
  const place = () => alice.log.evaluate((log, scroll) => {
    if (scroll) log.scrollTop = scroll;
    const rows = [...log.querySelectorAll('.text')];
    return rows.find((row) => row.textContent === 'message 74').getBoundingClientRect().top;
  }, scroll);
  let scroll = 120;
  const before = await place();
  scroll = 0;
  await expect.poll(() => alice.messages()).toEqual(all);
  expect(Math.abs(await place() - before)).toBeLessThan(2);
});

/** A picture in two colours, as a file. */
async function picture(page, type = 'image/png', [width, height] = [300, 200]) {
  const bytes = await page.evaluate(async ([type, width, height]) => {
    const canvas = document.createElement('canvas');
    Object.assign(canvas, { width, height });
    const context = canvas.getContext('2d');
    context.fillStyle = 'teal';
    context.fillRect(0, 0, width, height);
    context.fillStyle = 'orange';
    context.fillRect(0, 0, width / 2, height / 2);
    const blob = await new Promise((resolve) => { canvas.toBlob(resolve, type); });
    return [...new Uint8Array(await blob.arrayBuffer())];
  }, [type, width, height]);
  return Buffer.from(bytes);
}

test('sharing images', async ({ visitor, relay }) => {
  const [alice, bob] = [await visitor(), await visitor()];
  await alice.join('alice');
  await bob.join('bob');
  const button = alice.page.getByRole('button', { name: 'Share an image' });
  await expect(button).toBeHidden();
  await alice.say('/register some password');
  await alice.sees('Account alice created');
  await expect(button).toBeVisible();

  // With a place in it, as phones add to photos.
  const photo = await picture(alice.page, 'image/jpeg', [3000, 1500]);
  const place = Buffer.from('Exif\0\0GPS 51.5 N 0.1 W');
  const marker = Buffer.from([0xff, 0xe1, 0, place.length + 2]);
  const buffer = Buffer.concat([photo.subarray(0, 2), marker, place, photo.subarray(2)]);
  const chooser = alice.page.waitForEvent('filechooser');
  await button.click();
  await (await chooser).setFiles({ name: 'photo.jpg', mimeType: 'image/jpeg', buffer });
  const image = bob.log.getByRole('img', { name: 'Image from alice' });
  await expect(image).toBeVisible();
  await expect.poll(() => image.evaluate((img) => [img.naturalWidth, img.naturalHeight])).toEqual([2560, 1280]);
  await expect(image).toBeInViewport({ ratio: 1 });
  const url = await image.getAttribute('src');
  expect(url).toContain(`:${relay.port}/images/`);
  const stored = await (await fetch(url)).bytes();
  expect(Buffer.from(stored).includes('GPS')).toBe(false);

  // What is not an image is refused.
  await alice.page.locator('#files').setInputFiles({ name: 'x.png', mimeType: 'image/png', buffer: Buffer.from('no') });
  await alice.sees('not an image that your browser can open');
  await expect(button).toBeEnabled();

  const before = await picture(alice.page);
  await alice.page.locator('#line').evaluate((line, bytes) => {
    const clipboardData = new DataTransfer();
    clipboardData.items.add(new File([new Uint8Array(bytes)], 'x.png', { type: 'image/png' }));
    const event = new ClipboardEvent('paste', { clipboardData, bubbles: true, cancelable: true });
    // Firefox leaves files out of events made by scripts.
    if (!event.clipboardData.files.length) Object.defineProperty(event, 'clipboardData', { value: clipboardData });
    line.dispatchEvent(event);
  }, [...before]);
  await expect(bob.log.getByRole('img')).toHaveCount(2);

  // Deleting the message deletes the image.
  await alice.log.locator('.message').first().locator('.text').hover();
  alice.page.once('dialog', (dialog) => dialog.accept());
  await alice.page.getByRole('button', { name: 'Delete', exact: true }).click();
  await expect(bob.log.getByRole('img')).toHaveCount(1);
  await expect.poll(async () => (await fetch(url)).status).toBe(404);
  // Those who have seen it may still have a copy for a while.
  const carol = await visitor();
  await carol.join('carol');
  await bob.say(`look ${url}`);
  await carol.sees('This image is no longer there');

  // A spoiler stays one.
  const other = await bob.log.getByRole('img').first().getAttribute('src');
  await bob.say(`||${other}||`);
  const covered = alice.log.locator('.message').last();
  await expect(covered.getByRole('button', { name: 'Show the spoiler' })).toBeVisible();
  await expect(covered.getByRole('img')).toHaveCount(0);
  await covered.getByRole('button', { name: 'Show the spoiler' }).click();
  await expect(covered.getByRole('img')).toBeVisible();
});

test('what links are about', async ({ visitor }) => {
  const alice = await visitor();
  // The server does not open links to this machine, so the answer is made up.
  const asked = [];
  await alice.page.routeWebSocket(/./, (page) => {
    const server = page.connectToServer();
    page.onMessage((line) => {
      const [command, name, url] = line.split(' ');
      if (command !== 'PREVIEW') return server.send(line);
      asked.push(url);
      page.send(`:s PREVIEW ${name} HOST crabs.example`);
      page.send(`:s PREVIEW ${name} TITLE :All <b>about</b> crabs`);
      page.send(`:s PREVIEW ${name} DESCRIPTION :They walk sideways`);
      page.send(`:s PREVIEW ${name} END`);
    });
    server.onMessage((line) => {
      page.send(line);
      if (/^\S+ 005 /.test(line)) page.send(':s 005 alice relayirc/PREVIEWS :are supported');
    });
  });
  await alice.join('alice');
  await alice.say('/register some password');
  await alice.sees('Account alice created');
  for (let i = 0; i < 40; i += 1) await alice.say(`line ${i}`);
  await alice.say('see https://crabs.example/a_b. And ||https://secret.example||');
  const card = alice.log.locator('.preview');
  await expect(card).toHaveCount(1);
  await expect(card).toContainText('All <b>about</b> crabs');
  await expect(card).toContainText('crabs.example');
  await expect(card).toHaveAttribute('href', 'https://crabs.example/a_b');
  await expect(card).toBeInViewport({ ratio: 1 });

  await alice.say('/msg alice https://private.example');
  await alice.sees('private.example');
  await expect(card).toHaveCount(0);
  await alice.conversation('#lobby').click();
  await expect(card).toHaveCount(1);
  expect(asked).toEqual(['https://crabs.example/a_b']);
});
