// A real server for each test, and what people do with the page.

import { spawn } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { connect } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { test as base, expect } from '@playwright/test';

const BINARY = process.env.RELAYIRC_SERVER
  ?? fileURLToPath(new URL('../../../../target/debug/relayirc-server', import.meta.url));

class Relay {
  constructor(directory) {
    this.directory = directory;
    this.port = 0;
  }

  async start() {
    this.process = spawn(BINARY, [
      '--bind', '127.0.0.1:0', '--ws-bind', `127.0.0.1:${this.port}`, '--web-client',
      '--db', join(this.directory, 'irc.db'), '--rate', '1000', '--burst', '1000',
    ], { stdio: ['ignore', 'ignore', 'pipe'] });
    // Port 0 lets the system choose; the log says which it was.
    const lines = createInterface({ input: this.process.stderr });
    for await (const line of lines) {
      const [, port, websocket] = /listening local=127\.0\.0\.1:(\d+) .*websocket=(\w+)/.exec(line) ?? [];
      if (websocket === 'false') this.plainPort = Number(port);
      if (websocket === 'true') {
        this.port = Number(port);
        this.process.stderr.resume();
        return;
      }
    }
    throw new Error(`${BINARY} did not start`);
  }

  /** Sends messages quickly, as someone with another client. */
  async tell(nick, channel, texts) {
    const socket = connect(this.plainPort, '127.0.0.1');
    const lines = [`NICK ${nick}`, 'USER x 0 * :x', `JOIN ${channel}`,
      ...texts.map((text) => `PRIVMSG ${channel} :${text}`), 'QUIT'];
    socket.write(lines.map((line) => `${line}\r\n`).join(''));
    socket.resume();
    await new Promise((resolve, reject) => { socket.once('close', resolve).once('error', reject); });
  }

  async stop() {
    if (this.process.exitCode !== null) return;
    const ended = new Promise((resolve) => { this.process.once('exit', resolve); });
    this.process.kill();
    await ended;
  }
}

export class User {
  constructor(page, relay) {
    this.page = page;
    this.relay = relay;
    this.line = page.getByLabel('Message', { exact: true });
    this.log = page.getByRole('log');
    this.problems = [];
    page.on('pageerror', (error) => this.problems.push(String(error)));
    /** What happened since the page was opened, for `join`. */
    this.events = [];
    this.started = 0;
    const note = (what) => this.events.push(`${Date.now() - this.started} ms: ${what}`);
    page.on('console', (message) => note(`console: ${message.text()}`));
    page.on('requestfailed', (request) => note(`${request.url()} failed: ${request.failure()?.errorText}`));
    page.on('load', () => note('page loaded'));
    page.on('websocket', (socket) => {
      note('connecting');
      socket.once('framesent', () => note('first line sent'));
      socket.once('framereceived', () => note('first line received'));
      socket.on('socketerror', (error) => note(`connection failed: ${error}`));
      socket.on('close', () => note('connection closed'));
    });
  }

  /** Has the page report what reaches it, for `join`. Never what is typed. */
  async record() {
    await this.page.addInitScript(() => {
      for (const type of ['mousedown', 'mouseup', 'click', 'invalid', 'submit']) {
        addEventListener(type, ({ target }) => {
          if (target.closest?.('#connect')) console.log(`${type} on ${target.id || target.localName}`);
        }, true);
      }
    });
  }

  async enter(nick, { password = '', channels = '#lobby' } = {}) {
    this.events.length = 0;
    this.started = Date.now();
    await this.page.goto(`http://localhost:${this.relay.port}/`);
    await this.page.getByLabel('Nickname').fill(nick);
    if (password) await this.page.locator('#password').fill(password);
    await this.page.getByLabel('Channels').fill(channels);
    this.events.push(`${Date.now() - this.started} ms: pressing the button`);
    await this.page.getByRole('button', { name: 'Connect' }).click();
  }

  async join(nick, options) {
    await this.enter(nick, options);
    try {
      await this.sees(`${nick} joined`);
    } catch (error) {
      // This has happened on slow machines only, where nobody can look.
      const page = await this.page.locator('body').innerText();
      this.events.push(`the nickname typed is now '${await this.page.locator('#nick').inputValue()}'`);
      throw new Error(`${nick} could not join.\n${this.events.join('\n')}\nThe page: ${page}\n${error.message}`);
    }
  }

  async say(text) {
    await this.line.fill(text);
    await this.line.press('Enter');
  }

  async sees(text) {
    await expect(this.log).toContainText(text);
  }

  conversation(name) {
    return this.page.getByLabel('Conversations').getByRole('button', { name });
  }

  messages() {
    return this.log.locator('.message .text').allInnerTexts();
  }
}

export const test = base.extend({
  relay: async ({}, use) => {
    const directory = mkdtempSync(join(tmpdir(), 'relayirc-'));
    const relay = new Relay(directory);
    await relay.start();
    await use(relay);
    await relay.stop();
    rmSync(directory, { recursive: true });
  },

  /** Opens the page as another person, with storage of their own. */
  visitor: async ({ browser, relay, contextOptions }, use) => {
    const users = [];
    await use(async () => {
      const context = await browser.newContext(contextOptions);
      const user = new User(await context.newPage(), relay);
      await user.record();
      users.push(user);
      return user;
    });
    for (const user of users) {
      await user.page.context().close();
      expect(user.problems).toEqual([]);
    }
  },
});

export { expect };
