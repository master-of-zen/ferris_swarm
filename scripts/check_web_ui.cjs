// Exercise the embedded dashboard, real FFmpeg processes and a separate HTTPS worker.
// All paths, credentials and uploads stay under this test's temporary directory.
const assert = require('node:assert/strict');
const {execFileSync, spawn} = require('node:child_process');
const {once} = require('node:events');
const fs = require('node:fs');
const {tmpdir} = require('node:os');
const {join, resolve} = require('node:path');
const {pathToFileURL} = require('node:url');
const {setTimeout: delay} = require('node:timers/promises');
const {chromium} = require('playwright');

const target = process.env.CARGO_TARGET_DIR || join(__dirname,'../target');
const binary = resolve(process.env.FERRIS_SWARM_BIN || join(target,'release/ferris-swarm'));
const root = fs.mkdtempSync(join(tmpdir(),'ferris-web-'));
const instances = new Set();
const errors = [];
let browser;
const button = (parent, name) => parent.getByRole('button',{name,exact:true});
const click = (parent, name) => button(parent,name).click();
const dialog = page => page.getByRole('dialog');
const closed = page => dialog(page).waitFor({state:'hidden',timeout:25000});
const ffmpeg = args => execFileSync('ffmpeg',['-v','error','-nostdin',...args],{timeout:60000,maxBuffer:4<<20});

async function until(test, label, seconds = 60) {
  const deadline = Date.now() + seconds*1000;
  while (Date.now() < deadline) {
    const result = await test();
    if (result) return result;
    await delay(100);
  }
  throw new Error('Timed out waiting for '+label);
}

async function launch(name) {
  const home = join(root,name);
  fs.mkdirSync(home,{recursive:true});
  fs.writeFileSync(join(home,'config.toml'),'[worker]\ncpu_slots=2\n');
  const env = {...process.env,HOME:home,XDG_CACHE_HOME:home,XDG_CONFIG_HOME:home,XDG_DATA_HOME:home,TMPDIR:home};
  delete env.FERRIS_SWARM_TOKEN;
  const shortcut = join(home,'data/open.html');
  const child = spawn(binary,['web','--no-open','--no-mdns','--data-dir',join(home,'data')],{
    cwd:home,env,stdio:'ignore'
  });
  instances.add(child);
  child.on('exit',()=>instances.delete(child));
  await until(() => {
    assert.equal(child.exitCode,null,'Dashboard exited early');
    return fs.existsSync(shortcut);
  },'web service startup',30);
  if (process.platform !== 'win32') assert.equal(fs.statSync(shortcut).mode & 0o077,0);
  return {child, shortcut, home};
}

async function open(app,width=1366,theme='light') {
  const page = await browser.newPage({viewport:{width,height:860},colorScheme:theme,acceptDownloads:true});
  const file = pathToFileURL(app.shortcut).href;
  page.setDefaultTimeout(10000);
  page.on('pageerror',e=>errors.push(e.message));
  page.on('request',request=>{
    const url = new URL(request.url());
    if (request.url()!==file && url.hostname!=='127.0.0.1') errors.push('Unexpected external request');
  });
  await page.goto(file,{waitUntil:'domcontentloaded'});
  await page.waitForURL(/^http:/);
  await page.getByText('Connected',{exact:true}).waitFor();
  assert.equal(new URL(page.url()).hash,'','Private launch key was left in the address bar');
  return page;
}

async function quit(page,app) {
  await click(page,'Quit Ferris Swarm');
  await click(dialog(page),'Quit Ferris Swarm');
  await page.getByText('Ferris Swarm has stopped',{exact:true}).waitFor();
  await until(()=>app.child.exitCode!==null,'shutdown',30);
  assert.equal(app.child.exitCode,0);
  assert.equal(fs.existsSync(app.shortcut),false,'Expired shortcut still present');
  await page.close();
}

async function state(page) {
  return page.evaluate(async () => {
    const session = sessionStorage.getItem('session');
    const response = await fetch('/api/state',{headers:{'X-Ferris-Session':session}});
    if (!response.ok) throw new Error('State request failed');
    const text = await response.text();
    if (text.includes(session) || text.includes('fswarm://')) throw new Error('Private data in state');
    return JSON.parse(text);
  });
}

async function waitForJob(page, id, test, label) {
  return until(async () => {
    const job = (await state(page)).jobs.find(j=>j.id===id);
    if (job && test(job)) return job;
    if (job?.status==='failed') throw new Error('Job failed · '+job.error);
  },label,120);
}

function clip(name, duration, raw=false) {
  const file = join(root,name);
  ffmpeg(['-f','lavfi','-i',`testsrc2=size=384x216:rate=24:duration=${duration}`,
    '-f','lavfi','-i',`sine=frequency=410:duration=${duration}`,
    '-vf',"negate=enable='gte(mod(t,4),2)'",'-c:a','aac',
    ...(raw ? ['-c:v','ffv1'] : ['-c:v','libx264','-g','48','-bf','0']),file]);
  return file;
}

async function submit(page, label) {
  await click(dialog(page),label);
  await closed(page);
}

async function choose(page, files, codec='x264', preset=0) {
  const add = button(page,'Add videos');
  if (await add.getAttribute('data-act')==='add') await add.click();
  const clicked = page.waitForEvent('filechooser');
  if (await dialog(page).isVisible()) await dialog(page).locator('[data-act=choose]').click();
  else await add.click();
  await (await clicked).setFiles(files);
  if (!codec) return;
  await dialog(page).locator('[name=codec]').selectOption(codec);
  await dialog(page).locator('[name=preset]').selectOption(String(preset));
}

async function downloaded(page,id,source,frames,codec='h264') {
  const row = page.locator(`[data-job="${id}"]`);
  const [download] = await Promise.all([page.waitForEvent('download'),click(row,'Download')]);
  const file = join(root,id+'.mkv');
  await download.saveAs(file);
  const info = JSON.parse(execFileSync('ffprobe',['-v','error','-count_frames','-show_streams','-of','json',file],{timeout:30000}));
  const video = info.streams.find(s=>s.codec_type==='video');
  assert.equal(video.codec_name,codec);
  assert.equal(Number(video.nb_read_frames),frames);
  const audio = path => ffmpeg(['-i',path,'-map','0:a:0','-c','copy','-f','data','-']);
  assert.ok(audio(source).equals(audio(file)),'Audio changed during encoding');
  assert.ok(download.suggestedFilename().endsWith('.mkv'));
}

async function fits(page,width,section) {
  assert.ok(await page.evaluate(()=>{
    const el = document.querySelector('dialog[open]');
    return document.documentElement.scrollWidth <= innerWidth && (!el || el.scrollWidth <= el.clientWidth + 1);
  }),`${section} exceeds the ${width}px viewport`);
}

async function localTest(client, page, source) {
  const url = new URL(page.url()).origin;
  const forbidden = await fetch(url+'/api/state');
  assert.equal(forbidden.status,403);
  await choose(page,[{name:'bad.mp4',mimeType:'video/mp4',buffer:Buffer.from('invalid media')}]);
  await click(dialog(page),'Start encoding');
  await page.locator('#dialog-error').waitFor();
  assert.equal((await state(page)).jobs.length,0);
  await click(dialog(page),'Cancel');
  await choose(page,source,'x264',6);
  await dialog(page).locator('[name=mode]').selectOption('off');
  await dialog(page).getByText(/Pair workers from/).waitFor();
  await click(dialog(page),'Start encoding');
  await page.locator('#dialog-error').filter({hasText:/Pair a worker/}).waitFor();
  assert.equal((await state(page)).jobs.length,0);
  await dialog(page).locator('[name=mode]').selectOption('only');
  await submit(page,'Add to queue');
  const {jobs:[ready]} = await state(page);
  assert.equal(ready.status,'ready');
  await click(page,'Start');
  await waitForJob(page,ready.id,j=>j.report.verified>0,'first segment');
  await click(page,'Pause');
  await button(page,'Resume').waitFor();
  const paused = await waitForJob(page,ready.id,j=>j.status==='paused','durable pause');
  assert.ok(paused.report.verified>0);
  await page.reload();
  await click(page,'Resume');
  await page.reload();
  await button(page,'Download').waitFor({timeout:120000});
  assert.equal(await page.title(),'Finished · Ferris Swarm');
  const finished = await waitForJob(page,ready.id,j=>j.status==='finished','resume');
  assert.ok(finished.report.reused>=paused.report.verified);
  assert.ok(finished.report.reused_frames>=paused.report.verified_frames);
  assert.equal(finished.report.verified_frames,384);
  const row = page.locator(`[data-job="${ready.id}"]`);
  await row.locator('[data-act=expand]').click();
  const rate = await row.getByText('Run average',{exact:true}).locator('..').locator('.mono').textContent();
  const expected = (384-finished.report.reused_frames)*1000/(finished.stopped-finished.started);
  assert.equal(rate,expected.toFixed(1)+' fps');
  await downloaded(page,ready.id,source,384);
  await until(()=>!fs.existsSync(join(client.home,'data',ready.id,'work')),'temporary file cleanup');
  assert.ok(!fs.existsSync(join(client.home,'data',ready.id,'source.media')));
  assert.ok(fs.existsSync(source),'Original was removed');
  console.log('PASS file picker, invalid media rejection, pause, reload, verified resume, 384 decoded frames and matching AAC');
}

async function pairTest(page, worker, source) {
  await click(worker,'Workers');
  await click(worker,'Set CPU limit');
  await dialog(worker).locator('[name=slots]').fill('3');
  await submit(worker,'Save CPU limit');
  await worker.getByText(/3 CPU slots/).waitFor();
  assert.equal((await state(worker)).local.capacity.total_slots,3);
  await click(worker,'Start worker');
  assert.equal(await dialog(worker).locator('[name=slots]').getAttribute('max'),'3');
  await dialog(worker).locator('[name=port]').fill('0');
  await dialog(worker).locator('[name=slots]').fill('1');
  await submit(worker,'Start worker');
  assert.equal((await state(worker)).share.caps.capacity.total_slots,1);
  await click(worker,'Set CPU limit');
  await dialog(worker).getByText(/stop the shared worker/).waitFor();
  await dialog(worker).locator('.left').click();
  await closed(worker);
  await worker.context().grantPermissions(['clipboard-read','clipboard-write'],{origin:new URL(worker.url()).origin});
  await click(worker,'Copy pairing code');
  await worker.getByText(/Private pairing code copied/).waitFor();
  const privateCode = await worker.evaluate(async ()=>{
    const text = await navigator.clipboard.readText();
    await navigator.clipboard.writeText('');
    return text;
  });
  assert.ok(privateCode.length>40,'No private code copied');
  await click(page,'Workers');
  await click(page,'Pair worker');
  await dialog(page).locator('[name=code]').fill('not-a-code');
  await click(dialog(page),'Pair worker');
  await page.locator('#dialog-error').waitFor();
  await dialog(page).locator('[name=code]').fill(privateCode);
  await submit(page,'Pair worker');
  await click(page,'Name worker');
  await dialog(page).locator('[name=name]').fill('Studio workstation');
  await submit(page,'Save name');
  await page.getByText('Studio workstation',{exact:false}).first().waitFor();
  const saved = await state(page);
  assert.equal(Object.keys(saved.names).length,1);
  const [id] = Object.keys(saved.names);
  await click(page,'Queue');
  await choose(page,source);
  await dialog(page).locator('[name=mode]').selectOption('off');
  await dialog(page).getByLabel('Studio workstation').check();
  await submit(page,'Start encoding');
  const remote = (await state(page)).jobs.at(-1);
  assert.equal(remote.settings.mode,'off');
  assert.deepEqual(remote.settings.workers,[id]);
  const done = await waitForJob(page,remote.id,j=>j.status==='finished','remote encode');
  assert.equal(done.report.contributions[id],done.report.verified);
  await downloaded(page,remote.id,source,144);
  await click(page,'Timing');
  await page.locator('#scope').selectOption(remote.id);
  await page.locator('.timing tbody tr').first().waitFor();
  assert.equal(await page.locator('.timing tbody tr').count(),done.report.timings.length);
  assert.ok(done.report.timings.every(row=>row.worker===id && row.encode_ms>0));
  await click(page,'Matrix');
  await page.getByText('Studio workstation',{exact:true}).first().waitFor();
  await click(worker,'Stop worker');
  await submit(worker,'Stop worker');
  await button(worker,'Start worker').waitFor();
  await click(worker,'Set CPU limit');
  await dialog(worker).locator('[name=reset]').check();
  await submit(worker,'Save CPU limit');
  await worker.getByText(/2 CPU slots/).waitFor();
  await click(page,'Workers');
  await page.locator('.offline').first().waitFor();
  await click(page,'Forget');
  await submit(page,'Forget worker');
  await button(page,'Forget').waitFor({state:'hidden'});
  assert.equal(Object.keys((await state(page)).names).length,0);
  console.log('PASS second dashboard, start worker, invalid pairing, pair, rename, scoped remote encode, 144 decoded frames, matching AAC, stop and forget');
}

async function batchTest(page,source) {
  await click(page,'Queue');
  const binary = fs.readFileSync(source).toString('base64');
  await page.evaluate(content=>{
    const bytes = Uint8Array.from(atob(content),c=>c.charCodeAt(0));
    const transfer = new DataTransfer();
    for (let i=0;i<2;i++) transfer.items.add(new File([bytes],"літо <one> 'a'.mp4",{type:'video/mp4'}));
    window.dispatchEvent(new DragEvent('drop',{dataTransfer:transfer}));
  },binary);
  await dialog(page).locator('[name=codec]').selectOption('x264');
  await dialog(page).locator('[name=preset]').selectOption('0');
  await submit(page,'Add to queue');
  const rows = page.locator('.job');
  await rows.nth(1).waitFor();
  const ready = (await state(page)).jobs.filter(j=>j.status==='ready');
  assert.equal(ready.length,2);
  assert.notEqual(ready[0].id,ready[1].id);
  assert.equal(ready[0].name,ready[1].name);
  assert.equal(await page.locator('one').count(),0);
  await click(rows.first(),'Edit settings');
  await dialog(page).locator('[name=codec]').selectOption('x265');
  await dialog(page).locator('[name=preset]').selectOption('0');
  await submit(page,'Save settings');
  await click(page,'Increase concurrent jobs');
  await until(async()=>(await state(page)).limit===2,'two-job limit');
  await click(page,'Start all ready');
  await button(rows.last(),'Cancel job').waitFor();
  await click(rows.last(),'Cancel job');
  await submit(page,'Cancel job');
  await button(page,'Retry').waitFor();
  await click(page,'Retry');
  for (const job of ready) await waitForJob(page,job.id,j=>j.status==='finished','parallel jobs');
  await downloaded(page,ready[0].id,source,144,'hevc');
  await downloaded(page,ready[1].id,source,144);
  console.log('PASS drag and drop, same-name Unicode uploads, edit, concurrent jobs, cancel, retry, x265 and x264 downloads');
}

async function av1Test(page,source) {
  for (const [codec,preset] of [['svt-av1',6],['aom-av1',8]]) {
    // Exercise the first-use defaults for SVT, then an explicit AOM preset.
    await choose(page,source,codec === 'svt-av1' ? null : codec,preset);
    const form = dialog(page);
    assert.equal(await form.locator('[name=codec]').inputValue(),codec);
    assert.equal(await form.locator('[name=preset]').inputValue(),String(preset));
    assert.equal(await form.locator('[name=mode]').inputValue(),'only');
    assert.equal(await form.locator('[name=crf]').inputValue(),'28');
    await submit(page,'Start encoding');
    const job = (await state(page)).jobs.at(-1);
    const done = await waitForJob(page,job.id,j=>j.status==='finished',codec+' encode');
    assert.equal(done.report.contributions.local,done.report.verified);
    await downloaded(page,job.id,source,144,'av1');
    console.log(`PASS ${codec} preset ${preset}, 144 decoded frames and matching AAC`);
  }
}

async function widths(page) {
  for (const [width, colorScheme] of [[1366,'light'],[768,'dark'],[390,'dark'],[320,'light']]) {
    await page.setViewportSize({width,height:820});
    await page.emulateMedia({colorScheme});
    for (const name of ['Workers','Matrix','Timing','Events','Queue']) {
      await click(page,name);
      await fits(page,width,name);
    }
    await click(page,'Add videos');
    await dialog(page).locator('summary').click();
    await fits(page,width,'Add videos');
    await click(dialog(page),'Cancel');
    await click(page,'Workers');
    await click(page,'Pair worker');
    await fits(page,width,'Pair worker');
    await click(dialog(page),'Cancel');
    console.log(`PASS ${width}px ${colorScheme} · five views and dialogs`);
  }
}

async function main() {
  if (!fs.existsSync(binary)) throw new Error('Build ferris-swarm in release mode or set FERRIS_SWARM_BIN.');
  const original = clip('first.mkv',16,true);
  assert.ok(fs.statSync(original).size>2*1024*1024,'Test video must exceed the default request limit');
  const other = clip('other.mp4',6);
  browser = await chromium.launch({executablePath:process.env.CHROMIUM_BIN || undefined});
  let client = await launch('client');
  let page = await open(client);
  await localTest(client,page,original);
  const remote = await launch('worker');
  const worker = await open(remote,390,'dark');
  await pairTest(page,worker,other);
  await quit(worker,remote);
  await batchTest(page,other);
  await av1Test(page,other);
  await quit(page,client);
  client = await launch('client');
  page = await open(client);
  const restored = await state(page);
  assert.equal(restored.limit,2);
  assert.equal(restored.jobs.length,6);
  assert.ok(restored.jobs.every(j=>j.status==='finished'));
  await widths(page);
  await click(page,'Queue');
  await page.locator('.job [data-act=remove]').first().click();
  await submit(page,'Remove job');
  assert.equal((await state(page)).jobs.length,5);
  assert.ok(fs.existsSync(original) && fs.existsSync(other));
  await quit(page,client);
  assert.deepEqual(errors,[]);
  console.log('PASS restart, history, removal, originals intact and clean shutdown');
}

async function cleanup() {
  await browser?.close();
  await Promise.all([...instances].map(async child=>{
    const stopped = once(child,'exit');
    const timer = setTimeout(()=>child.kill('SIGKILL'),15000);
    child.kill('SIGTERM');
    try { await stopped; } finally { clearTimeout(timer); }
  }));
  fs.rmSync(root,{recursive:true});
}

for (const signal of ['SIGINT','SIGTERM']) process.once(signal,()=>{
  for (const child of instances) child.kill('SIGTERM');
  void browser?.close();
});
main().catch(error=>{
  // Browser diagnostics can contain the private startup URL or typed values.
  console.error(String(error).replace(/#[a-f0-9]{32}/gi,'#private')
    .replace(/fswarm:\/\/[^\s"']+/g,'[redacted]').slice(0,1200));
  process.exitCode=1;
}).finally(cleanup);
