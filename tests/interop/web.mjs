// Uses the web interface of a daemon like a person would, and prints what it shows.
//
// Usage: node tests/interop/web.mjs <address> <screenshot.png>
// `CHROME` is the path of the browser. It runs without a window, and with a new profile.

import { spawn } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const [address, screenshot] = process.argv.slice(2);
const chrome =
  process.env.CHROME ??
  '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const MAGNET =
  'magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=linked';

const profile = mkdtempSync(join(tmpdir(), 'tr-web-'));
const browser = spawn(
  chrome,
  [
    '--headless=new',
    '--remote-debugging-port=0',
    `--user-data-dir=${profile}`,
    '--no-first-run',
    '--window-size=1200,800',
    'about:blank',
  ],
  { stdio: ['ignore', 'ignore', 'pipe'] },
);
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** The browser prints where it can be controlled. */
const endpoint = await new Promise((resolve, reject) => {
  let text = '';
  browser.stderr.on('data', (data) => {
    text += data;
    const match = /ws:\/\/[^/]+/.exec(text);
    if (match) {
      resolve(match[0].replace('ws:', 'http:'));
    }
  });
  browser.on('exit', () => reject(new Error(text)));
});
const targets = await (await fetch(`${endpoint}/json`)).json();
const page = targets.find((target) => target.type === 'page');
const socket = new WebSocket(page.webSocketDebuggerUrl);
await new Promise((resolve) => socket.addEventListener('open', resolve));

const problems = [];
const waiting = new Map();
let lastId = 0;
socket.addEventListener('message', ({ data }) => {
  const message = JSON.parse(data);
  waiting.get(message.id)?.(message.result);
  if (message.method === 'Runtime.exceptionThrown') {
    problems.push(message.params.exceptionDetails.exception?.description);
  } else if (
    message.method === 'Network.responseReceived' &&
    message.params.response.status >= 400 &&
    // This is how the page gets its session ID.
    message.params.response.status !== 409
  ) {
    problems.push(
      `${message.params.response.status} ${message.params.response.url}`,
    );
  } else if (message.method === 'Network.loadingFailed') {
    problems.push(message.params.errorText);
  }
});
const call = (method, params = {}) =>
  new Promise((resolve) => {
    lastId += 1;
    waiting.set(lastId, resolve);
    socket.send(JSON.stringify({ id: lastId, method, params }));
  });
const evaluate = async (expression) => {
  const { exceptionDetails, result } = await call('Runtime.evaluate', {
    expression,
    returnByValue: true,
  });
  if (exceptionDetails) {
    throw new Error(`${expression}: ${exceptionDetails.exception.description}`);
  }
  return result.value;
};
const until = async (expression) => {
  for (let i = 0; i < 100; ++i) {
    if (await evaluate(expression)) {
      return;
    }
    await sleep(100);
  }
  throw new Error(`timed out: ${expression}`);
};
const rows = `[...document.querySelectorAll('#torrent-list > .torrent')]`;
const show = async (title, selector) => {
  const text = await evaluate(
    `[...document.querySelectorAll('${selector}')].map((e) => e.innerText).join('\\n')`,
  );
  console.log(`--- ${title}\n${text.replaceAll(/\n\s*\n+/g, '\n')}`);
};
const click = (action) =>
  evaluate(`document.querySelector('button[data-action="${action}"]').click()`);

try {
  await call('Runtime.enable');
  await call('Network.enable');
  await call('Page.enable');
  await call('Page.navigate', { url: address });
  await until(`${rows}.length === 1`);
  await show('one torrent', '#torrent-list > .torrent');

  await click('open-torrent');
  await until(`document.querySelector('.open-torrent #free-space-text').innerText !== ''`);
  await evaluate(`{
    const dialog = document.querySelector('.open-torrent');
    dialog.querySelector('input[type=url]').value = ${JSON.stringify(MAGNET)};
    dialog.querySelector('#auto-start-check').checked = false;
    [...dialog.querySelectorAll('button')].find((b) => b.innerText === 'Add').click();
  }`);
  await until(`${rows}.length === 2`);
  await show('after adding a magnet link', '#torrent-list > .torrent');

  const select = (name) =>
    evaluate(`${rows}.find((e) => e.innerText.includes('${name}'))
      .dispatchEvent(new MouseEvent('click', { bubbles: true }))`);
  const row = `${rows}.find((e) => e.innerText.includes('ThisIsMyTorrent')).innerText`;
  await select('ThisIsMyTorrent');
  await click('resume-selected-torrents');
  await until(`!${row}.includes('Paused')`);
  await click('pause-selected-torrents');
  await until(`${row}.includes('Paused')`);
  await click('show-inspector');
  await until(`document.querySelector('.inspector-info-page')?.innerText.includes('25')`);
  await show('details', '.inspector-info-page');
  const { data } = await call('Page.captureScreenshot');
  writeFileSync(screenshot, Buffer.from(data, 'base64'));
  await sleep(500);
} finally {
  browser.kill();
  await new Promise((resolve) => browser.on('exit', resolve));
  rmSync(profile, { force: true, maxRetries: 5, recursive: true });
}
console.log(`--- problems\n${problems.join('\n')}`);
process.exit(problems.length === 0 ? 0 : 1);
