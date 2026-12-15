// Optional offline prototype smoke test. Run with Node and Playwright's Chromium.
const assert = require('node:assert/strict');
const { join } = require('node:path');
const { pathToFileURL } = require('node:url');
const { chromium } = require('playwright');

const url = pathToFileURL(join(__dirname, '../docs/designs/web-ui.html')).href;

async function walkthrough(browser, width, colorScheme) {
  const page = await browser.newPage({
    viewport: { width, height: 840 },
    hasTouch: width < 620,
    colorScheme,
  });
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  page.on('request', request => {
    if (request.url() !== url) errors.push('Unexpected request ' + request.url());
  });
  page.setDefaultTimeout(5000);
  const locate = (action, id) => page.locator(
    '[data-act="' + action + '"]' + (id === undefined ? '' : '[data-id="' + id + '"]'),
  ).first();
  const click = (action, id) => locate(action, id).click();
  const focus = () => page.evaluate(() => document.activeElement.dataset.act);
  const text = selector => page.locator(selector).first().innerText();
  const fits = async name => {
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth),
      name + ' overflows at ' + width);
  };
  try {
    await page.clock.install({ time: new Date('2026-01-01T00:00:00Z') });
    await page.goto(url);
    await page.clock.pauseAt(new Date('2026-01-01T00:01:00Z'));
    await click('theme');
    await click('machine', 'lyra');
    assert.match(await text('.fs-host-heading'), /lyra/);
    const seq = await locate('segment').getAttribute('data-seq');
    await click('segment');
    assert.ok((await text('.fs-seg-info')).includes('Segment #' + seq));
    await fits('Segment');
    await click('job-matrix');
    await click('matrix-mode', 'verified');
    assert.equal(await text('.fs-cross-foot .fs-cross-total'), '609');
    await fits('Matrix');
    await click('cross', '41-orion');
    await click('time-pair');
    assert.equal(await page.inputValue('[name=timing]'), '41');
    await click('timing-select', 'vega');
    assert.match(await text('.fs-msg'), /vega/);
    await fits('Timing');
    await click('nav', 'events');
    await click('events-issues');
    await fits('Events');
    await page.locator('.fs-issue button').click();
    await click('resume', '43');
    assert.match(await text('.fs-flash'), /resume next/);
    assert.equal(await locate('remove', '43').count(), 0);
    await click('pause', '43');
    assert.match(await text('.fs-flash'), /78 verified segments saved/);
    await click('remove', '43');
    assert.match(await text('.fs-detail .fs-bottom'), /discard 78 verified segments/);
    await click('keep');
    assert.equal(await focus(), 'remove');
    await click('resume', '43');
    await click('more');
    assert.match(await text('.fs-detail .fs-state'), /Encoding/);
    await click('pause', '43');
    assert.match(await text('.fs-detail .fs-state'), /Paused/);
    await click('close');
    await click('play-demo');
    await page.clock.fastForward(1200);
    await click('play-demo');
    assert.equal(await locate('play-demo').getAttribute('aria-pressed'), 'false');
    await fits('Queue');
    await click('open', '45');
    await click('remove');
    await page.keyboard.press('Escape');
    assert.equal(await locate('confirm').count(), 0);
    assert.equal(await focus(), 'remove');
    await page.keyboard.press('Escape');
    assert.equal(await focus(), 'open');
    await click('open', '45');
    await click('remove');
    await click('confirm');
    assert.equal(await locate('open', '45').count(), 0);
    assert.equal(await focus(), 'dismiss');
    await click('nav', 'finished');
    await click('open', '40');
    await click('reuse');
    assert.equal(await page.inputValue('[name=enc]'), 'SVT-AV1');
    await page.keyboard.press('Escape');
    assert.equal(await focus(), 'reuse');
    await click('reuse');
    await click('back');
    assert.equal(await focus(), 'reuse');
    await click('reuse');
    await click('samples');
    await click('omit', '0');
    const file = { name: "-A friend's trip.mp4", mimeType: 'video/mp4', buffer: Buffer.from('test') };
    await page.setInputFiles('input[type=file]', [
      file, file,
      { ...file, name: 'empty.mp4', buffer: Buffer.alloc(0) },
      { ...file, name: 'notes.txt', mimeType: 'text/plain' },
      { ...file, name: "-A friend's trip.mkv" },
    ]);
    const feedback = await text('.fs-form-error');
    for (const reason of ['already selected', 'unsupported file type', 'empty file']) {
      assert.ok(feedback.includes(reason), feedback);
    }
    await page.fill('[name=crf]', '64');
    assert.ok(await locate('submit').isDisabled());
    assert.ok(await locate('copy').isDisabled());
    await page.fill('[name=crf]', '28.5');
    assert.ok(await locate('copy').isDisabled());
    await page.selectOption('[name=enc]', 'x264');
    await page.fill('[name=crf]', '28.5');
    await page.selectOption('[name=preset]', '0');
    await page.check('[name=checkOnly]');
    const commands = await page.inputValue('[name=commands]');
    assert.equal(commands.split('\n').length, 3);
    assert.ok(commands.includes("--local only --codec x264 --crf 28.5 --preset 0 --dry-run -- './-A friend'\\''s trip.mp4'"));
    assert.ok(commands.includes('trip.encoded-2.mkv'));
    assert.ok(!commands.includes('--overwrite'));
    await fits('Command builder');
    await click('copy');
    await page.locator('.fs-copy-status:not(:empty)').waitFor();
    await click('submit');
    await page.clock.runFor(3000);
    assert.match(await text('.fs-flash'), /3 videos added/);
    assert.equal(await focus(), 'dismiss');
    await click('nav', 'events');
    await click('events-all');
    assert.match(await text('.fs-body'), /Simulated upload/);
    if (width === 390) {
      await click('nav', 'queue');
      await click('play-demo');
      await page.clock.runFor(180000);
      assert.equal(await locate('play-demo').getAttribute('aria-pressed'), 'false');
      assert.match(await text('.fs-tools'), /In queue 1/);
      await click('resume', '43');
      await click('play-demo');
      await page.clock.runFor(60000);
      assert.match(await text('.fs-body'), /No videos in the queue/);
      await click('nav', 'finished');
      assert.match(await text('.fs-tools'), /Finished 12/);
      await fits('Finished jobs');
    }
    assert.deepEqual(errors, []);
    console.log('PASS', width, colorScheme);
  } finally {
    await page.close();
  }
}

async function main() {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_BIN });
  try {
    for (const [width, theme] of [[1366, 'light'], [768, 'dark'], [390, 'dark'], [320, 'light']]) {
      await walkthrough(browser, width, theme);
    }
  } finally {
    await browser.close();
  }
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
