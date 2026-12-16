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
  const previous = fs.existsSync(shortcut) ? fs.readFileSync(shortcut) : null;
  const child = spawn(binary,['web','--no-open','--no-mdns','--data-dir',join(home,'data')],{
    cwd:home,env,stdio:'ignore'
  });
  instances.add(child);
  child.on('exit',()=>instances.delete(child));
  await until(() => {
    assert.equal(child.exitCode,null,'Dashboard exited early');
    if (!previous) return fs.existsSync(shortcut);
    // Hard stops leave the old shortcut behind until the next launch.
    try { return !fs.readFileSync(shortcut).equals(previous); }
    catch (err) { if (err.code!=='ENOENT') throw err; }
  },'web service startup',30);
  if (process.platform !== 'win32') assert.equal(fs.statSync(shortcut).mode & 0o077,0);
  return {child, shortcut, home};
}

async function open(app,width=1366,theme='light') {
  const page = await browser.newPage({viewport:{width,height:860},colorScheme:theme,acceptDownloads:true});
  return connect(page,app);
}

async function connect(page,app) {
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
  if (!await dialog(page).isVisible() && await add.getAttribute('data-act')==='add') await add.click();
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
  return {video,name:download.suggestedFilename()};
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
  await page.locator('.tabs [data-id=finished]').click();
  await page.reload();
  await page.getByText('No finished videos yet',{exact:true}).waitFor();
  await page.locator('[data-act=filter][data-id=queue]').click();
  await click(page,'Start');
  await page.locator('[data-act=expand]:focus').waitFor();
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
  await page.locator('[data-act=filter][data-id=queue]').click();
  await page.reload();
  await page.getByText('Queue is clear',{exact:true}).waitFor();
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
  await worker.locator('.sharing').getByText(/This computer only/).waitFor();
  await fits(worker,390,'Sharing locally');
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
  await worker.evaluate(()=>{
    navigator.clipboard.writeText = async () => { throw new Error('Clipboard blocked'); };
  });
  await click(worker,'Copy pairing code');
  const reveal = dialog(worker).getByLabel('Show private code');
  await reveal.waitFor();
  assert.equal(await dialog(worker).locator('[readonly]').getAttribute('type'),'password');
  assert.ok(await reveal.evaluate(el=>el===document.activeElement));
  await worker.keyboard.press('Space');
  await worker.keyboard.press('ControlOrMeta+c');
  assert.ok(await worker.evaluate(async ()=>{
    delete navigator.clipboard.writeText;
    const copied = await navigator.clipboard.readText();
    await navigator.clipboard.writeText('');
    return !!copied && copied===document.querySelector('dialog [readonly]').value;
  }),'Could not manually copy the revealed code');
  await worker.keyboard.press('Escape');
  await closed(worker);
  console.log('PASS clipboard fallback, masked by default, keyboard reveal and manual copy');
  await click(page,'Workers');
  await click(page,'Pair worker');
  await dialog(page).locator('[name=code]').fill('not-a-code');
  await click(dialog(page),'Pair worker');
  await page.locator('#dialog-error').waitFor();
  await dialog(page).locator('[name=code]').fill(privateCode);
  await submit(page,'Pair worker');
  await click(page,'Name worker');
  await dialog(page).locator('[name=name]').fill('This computer');
  await submit(page,'Save name');
  await page.locator('.worker h3').filter({hasText:/This computer \([a-f0-9]{8}\)/}).waitFor();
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
  await click(page,'Events');
  await page.locator('.message').filter({hasText:'Studio workstation'}).first().waitFor();
  assert.ok(!(await page.locator('.timeline').innerText()).includes(id));

  // Keep a second job waiting for this specific worker while removing its pairing.
  await click(page,'Queue');
  await choose(page,source,'x264',2);
  const form = dialog(page);
  await form.locator('[name=mode]').selectOption('off');
  await form.getByLabel('Studio workstation').check();
  await form.locator('[name=crf]').fill('19.8');
  await form.locator('summary').click();
  await form.locator('[name=pixel_format]').selectOption('yuv420p10le');
  await form.locator('[name=options]').fill('keyint=48\nref=2');
  await submit(page,'Add to queue');
  const pending = (await state(page)).jobs.at(-1);
  assert.deepEqual(pending.settings.workers,[id]);
  await click(worker,'Stop worker');
  await submit(worker,'Stop worker');
  await button(worker,'Start worker').waitFor();
  await click(worker,'Set CPU limit');
  await dialog(worker).locator('[name=reset]').check();
  await submit(worker,'Save CPU limit');
  await worker.getByText(/2 CPU slots/).waitFor();
  let releaseProbe;
  const held = new Promise(resolve=>{releaseProbe=resolve;});
  await page.route('**/api/workers',route=>held.then(()=>route.continue()),{times:1});
  try {
    await click(page,'Workers');
    await page.getByText('Checking workers…',{exact:true}).waitFor();
    assert.equal(await page.locator('.worker .ready').count(),0,'Stale worker shown as ready');
  } finally { releaseProbe(); }
  await page.locator('.offline').first().waitFor();
  await click(page,'Forget');
  await form.getByText(/Studio workstation/).waitFor();
  await submit(page,'Forget worker');
  await button(page,'Forget').waitFor({state:'hidden'});
  assert.equal(Object.keys((await state(page)).names).length,0);
  console.log('PASS second dashboard, start worker, invalid pairing, pair, rename, scoped remote encode, 144 decoded frames, matching AAC, stop and forget');
  await click(page,'Queue');
  const row = page.locator(`[data-job="${pending.id}"]`);
  await row.getByText('Unpaired',{exact:true}).waitFor();
  assert.equal(await button(row,'Start').count(),0);
  await click(row,'Manage workers');
  await button(page,'Pair worker').waitFor();
  await page.goBack();
  await click(row,'Edit settings');
  assert.ok(await form.locator('[name=crf]').evaluate(el=>el.value==='19.8' && el.validity.valid));
  await form.getByText(/no longer paired/).waitFor();
  await click(form,'Cancel');
  await row.locator('[data-act=expand]').click();
  await row.locator('.inspector').getByText(/keyint=48/).waitFor();
  await click(row,'Reuse settings');
  await choose(page,source,null);
  assert.equal(await form.locator('[name=mode]').inputValue(),'only');
  await submit(page,'Start encoding');
  const copy = (await state(page)).jobs.at(-1);
  assert.notEqual(copy.id,pending.id);
  assert.deepEqual(copy.settings,{...pending.settings,mode:'only',workers:[]});
  const encoded = await waitForJob(page,copy.id,j=>j.status==='finished','reused encoder settings');
  const original = (await state(page)).jobs.find(j=>j.id===pending.id);
  assert.equal(original.started,null);
  await click(row,'Remove job');
  await submit(page,'Remove job');
  await page.locator('.tabs [data-id=finished]').click();
  const output = page.locator(`[data-job="${copy.id}"]`);
  await output.locator('[data-act=expand]').click();
  const direction = encoded.output_bytes > encoded.bytes ? 'larger' : 'smaller';
  await output.locator('.inspector').getByText(new RegExp('% '+direction)).waitFor();
  const decoded = await downloaded(page,copy.id,source,144);
  assert.equal(decoded.video.pix_fmt,'yuv420p10le');
  await click(output,'Remove job');
  await submit(page,'Remove job');
  console.log('PASS worker names, unpaired job recovery, fractional CRF, local-only settings reuse, 144 decoded 10-bit frames, matching AAC and size comparison');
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
  assert.notEqual(await rows.first().locator('.title').innerText(),await rows.last().locator('.title').innerText());
  assert.equal(await page.locator('one').count(),0);
  await click(rows.first(),'Edit settings');
  await dialog(page).locator('[name=codec]').selectOption('x265');
  await dialog(page).locator('[name=preset]').selectOption('0');
  await submit(page,'Save settings');
  await rows.first().locator('[data-act=edit]:focus').waitFor();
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
  const second = await downloaded(page,ready[1].id,source,144);
  assert.match(second.name,/\(2\)\.x264\.mkv$/);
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

async function interruptedBatchTest(client,page,source) {
  await page.setViewportSize({width:320,height:568});
  const count = (await state(page)).jobs.length;
  await choose(page,source);
  // Hold the initial disk-space check. Stop must work before an upload starts.
  let release;
  const held = new Promise(resolve=>{release=resolve;});
  await page.route('**/api/jobs/check',async route=>{await held; await route.abort();},{times:1});
  try {
    await Promise.all([page.waitForRequest('**/api/jobs/check'),click(dialog(page),'Start encoding')]);
    await click(dialog(page),'Stop upload');
    await page.locator('#dialog-error').filter({hasText:/Upload stopped/}).waitFor({timeout:3000});
    assert.equal((await state(page)).jobs.length,count);
    assert.equal(await dialog(page).locator('.file').count(),1);
  } finally { release(); }
  await click(dialog(page),'Cancel');

  const good = {name:'duplicate.mp4',mimeType:'video/mp4',buffer:fs.readFileSync(source)};
  const bad = {...good,name:'broken.mp4',buffer:Buffer.from('invalid media')};
  await choose(page,[good,bad,good]);
  await click(dialog(page),'Add to queue');
  const error = page.locator('#dialog-error').filter({hasText:/2 of 3 added/});
  await error.waitFor();
  assert.ok(await error.evaluate(el=>{
    const rect = el.getBoundingClientRect();
    return rect.top>=0 && rect.bottom<=document.querySelector('.dialog-actions').getBoundingClientRect().top;
  }),'Mobile upload errors must be visible above the actions');
  assert.equal(await dialog(page).locator('.file').count(),1);
  await click(dialog(page),'Remove broken.mp4');
  assert.ok(await error.isHidden());
  assert.ok(await button(dialog(page),'Start encoding').isDisabled());
  assert.ok(await button(dialog(page),'Add to queue').isDisabled());
  await click(dialog(page),'Cancel');
  await page.setViewportSize({width:1366,height:860});
  const [first,second] = (await state(page)).jobs.slice(count);
  const input = join(client.home,'data',first.id,'source.media');
  fs.renameSync(input,input+'.held');
  await click(page,'Start all ready');
  await page.locator(`[data-job="${first.id}"] .qerror`).filter({hasText:/missing/}).waitFor();
  await waitForJob(page,second.id,j=>j.status==='finished','second job after a missing upload');
  fs.renameSync(input+'.held',input);
  await click(page,'Retry');
  await waitForJob(page,first.id,j=>j.status==='finished','restored upload');
  const a = await downloaded(page,first.id,source,144);
  const b = await downloaded(page,second.id,source,144);
  assert.notEqual(a.name,b.name);
  assert.equal(await page.locator('.job').first().getAttribute('data-job'),first.id);
  await click(page,'Timing');
  assert.equal(await page.locator('#scope').inputValue(),first.id);
  await page.locator('.timing-file [data-act=inspect]').click();
  await page.locator(`[data-job="${first.id}"] .inspector`).waitFor();
  await click(page,'Add videos');
  await page.goBack();
  await closed(page);
  await page.locator('.timing').waitFor();
  await page.goForward();
  await page.locator(`[data-job="${first.id}"] .inspector`).waitFor();
  console.log('PASS stop during initial check, partial mobile upload, missing input, independent batch jobs and distinct downloads');
  console.log('PASS completion order, Timing to job, Back dismisses idle forms and Forward retains job details');
}

async function trackTest(page,source) {
  const angles = join(root,'angles.mp4');
  ffmpeg(['-i',source,'-map','0:v','-map','0:v','-map','0:a','-c','copy',angles]);
  const name = 'An extended recording of a concert with multiple cameras · take 012.mp4';
  const input = file=>({name,mimeType:'video/mp4',buffer:fs.readFileSync(file)});
  await page.setViewportSize({width:320,height:568});
  await choose(page,[input(angles),input(source)]);
  const form = dialog(page);
  await form.locator('summary').click();
  const options = form.locator('[name=options]');
  await options.fill('not-an-option=1');
  await form.locator('summary').click();
  let checks = 0;
  const countChecks = request=>{if (request.url().endsWith('/api/jobs/check')) checks++;};
  page.on('request',countChecks);
  await click(form,'Add to queue');
  await form.locator('#dialog-error').filter({hasText:'not-an-option'}).waitFor();
  page.off('request',countChecks);
  assert.equal(checks,1);
  assert.equal(await form.locator('.file').count(),2);
  assert.ok(await options.evaluate(el=>el===document.activeElement && el.closest('details').open));
  await options.fill('keyint=48');
  await submit(page,'Add to queue');
  const [first,second] = (await state(page)).jobs.slice(-2);
  const row = id=>page.locator(`[data-job="${id}"]`);
  const warning = /first of 2 video tracks/;
  await row(first.id).getByText(warning).waitFor();
  assert.equal(await row(second.id).locator('.qerror').count(),0);
  assert.ok(await row(second.id).locator('.filename').evaluate(el=>{
    const tail = el.lastElementChild;
    return el.textContent===el.title && tail.textContent.endsWith('(2).mp4') &&
      tail.getBoundingClientRect().right<=el.getBoundingClientRect().right+1;
  }),'Duplicate suffix was clipped');
  await click(row(first.id),'Edit settings');
  await dialog(page).getByText(warning).waitFor();
  await submit(page,'Save and start');
  await waitForJob(page,first.id,j=>j.status==='finished','multi-track video');
  await page.locator('.tabs [data-id=finished]').click();
  await row(first.id).getByText(warning).waitFor();
  await downloaded(page,first.id,source,144);
  await click(row(first.id),'Remove job');
  await submit(page,'Remove job');
  await page.locator('.tabs [data-id=queue]').click();
  await click(row(second.id),'Remove job');
  await submit(page,'Remove job');
  await page.setViewportSize({width:1366,height:860});
  console.log('PASS shared settings correction, long duplicate names and multi-track warning before and after encoding');
}

async function correctionTest(client,page,source) {
  const screen = join(root,'conference.mkv');
  ffmpeg(['-f','lavfi','-i','testsrc=size=397x247:rate=24:duration=3',
    '-f','lavfi','-i','sine=frequency=360:duration=3','-c:v','libx264','-pix_fmt','yuv444p','-g','48','-c:a','aac',screen]);
  const portrait = join(root,'portrait.mov');
  ffmpeg(['-display_rotation','90','-i',source,'-c','copy',portrait]);
  await choose(page,[screen,portrait],'x264',2);
  const form = dialog(page);
  const codec = form.locator('[name=codec]');
  const quality = form.locator('[name=crf]');
  const options = form.locator('[name=options]');
  await quality.fill('22.5');
  await form.locator('summary').click();
  await options.fill('keyint=48');
  await codec.selectOption('x265');
  assert.equal(await quality.inputValue(),'22.5');
  assert.equal(await options.inputValue(),'');
  await quality.fill('26');
  await codec.selectOption('aom-av1');
  assert.equal(await options.inputValue(),'');
  await codec.selectOption('x264');
  assert.equal(await quality.inputValue(),'22.5');
  assert.equal(await form.locator('[name=preset]').inputValue(),'2');
  assert.equal(await options.inputValue(),'keyint=48');
  await submit(page,'Start encoding');
  const [review,phone] = (await state(page)).jobs.slice(-2);
  assert.equal(review.status,'needs_settings');
  assert.equal(review.started,null);
  assert.equal(review.report.verified,0);
  assert.ok(fs.existsSync(join(client.home,'data',review.id,'source.media')));
  assert.deepEqual([phone.video.width,phone.video.height],[216,384]);
  await waitForJob(page,phone.id,j=>j.status==='finished','rotated phone video');
  const row = page.locator(`[data-job="${review.id}"]`);
  await page.setViewportSize({width:320,height:568});
  await click(row,'Fix settings');
  const format = form.locator('[name=pixel_format]');
  assert.ok(await format.evaluate(el=>{
    const rect = el.getBoundingClientRect();
    return rect.top>=0 && rect.bottom<=document.querySelector('.dialog-actions').getBoundingClientRect().top;
  }),'The setting to fix must be visible when the dialog opens');
  assert.ok(await format.evaluate(el=>el.required && !el.validity.valid));
  assert.deepEqual(await format.evaluate(el=>[...el.options].map(o=>o.value)),['','yuv444p10le']);
  await format.selectOption('yuv444p10le');
  await submit(page,'Save and start');
  await waitForJob(page,review.id,j=>j.status==='finished','corrected screen recording');
  const corrected = await downloaded(page,review.id,screen,72);
  assert.deepEqual([corrected.video.width,corrected.video.height,corrected.video.pix_fmt],[397,247,'yuv444p10le']);
  await page.setViewportSize({width:1366,height:860});
  const {video} = await downloaded(page,phone.id,portrait,144);
  assert.deepEqual([video.width,video.height],[216,384]);
  console.log('PASS per-encoder drafts, portrait dimensions and correction without re-upload, 216 decoded frames and matching AAC');

  // With both tabs populated, keep the chosen filter, inspector and event scope.
  await choose(page,source);
  await submit(page,'Add to queue');
  const finished = page.locator('.tabs [data-id=finished]');
  await page.locator('[data-act=filter][data-id=queue][aria-pressed=true]').waitFor();
  await finished.click();
  await row.locator('[data-act=expand]').click();
  await page.reload();
  await row.locator('.inspector').waitFor();
  assert.equal(await finished.getAttribute('aria-pressed'),'true');
  await click(row,'Events');
  await page.locator('#issues').check();
  await page.reload();
  await page.locator('#issues').waitFor();
  assert.ok(await page.locator('#issues').isChecked());
  assert.equal(await page.locator('#scope').inputValue(),review.id);
  await page.locator('.event .title').first().click();
  await row.locator('.inspector').waitFor();
  await page.goBack();
  await page.locator('#issues').waitFor();
  assert.ok(await page.locator('#issues').isChecked());
  assert.equal(await page.locator('#scope').inputValue(),review.id);
  await page.goForward();
  await click(row,'Segment timing');
  await page.locator('#scope').selectOption(phone.id);
  await click(page,'Events');
  assert.equal(await page.locator('#scope').inputValue(),review.id);
  assert.ok(await page.locator('#issues').isChecked());
  await click(page,'Matrix');
  await click(page,'Timing');
  assert.equal(await page.locator('#scope').inputValue(),phone.id);
  await click(page,'Queue');
  await row.locator('.inspector').waitFor();
  console.log('PASS Back and Forward through job details, independent Timing and Events filters');
  const output = join(client.home,'data',review.id,'result.mkv');
  fs.renameSync(output,output+'.held');
  await click(row,'Download');
  await row.locator('.qerror').filter({hasText:/missing/}).waitFor();
  assert.equal(new URL(page.url()).pathname,'/');
  assert.ok(await page.locator('nav').isVisible());
  fs.renameSync(output+'.held',output);
  await downloaded(page,review.id,screen,72);
  await row.locator('.qerror').waitFor({state:'hidden'});
  console.log('PASS reload with mixed queue and event filters, missing download stays in dashboard, restored output downloads');
}

async function restartTest(source) {
  let app = await launch('restart');
  let page = await open(app);
  await choose(page,source,'x264',7);
  await submit(page,'Add to queue');
  const other = await open(app);
  await click(other,'Edit settings');
  await click(page,'Edit settings');
  await dialog(page).locator('[name=crf]').fill('21');
  await submit(page,'Save settings');
  await dialog(other).locator('[name=preset]').selectOption('6');
  await click(dialog(other),'Save settings');
  await other.locator('#dialog-error').filter({hasText:/changed in another tab/}).waitFor();
  const [job] = (await state(page)).jobs;
  assert.equal(job.settings.crf,21);
  assert.equal(job.settings.preset,7);
  await other.close();
  await click(page,'Start');
  const running = await waitForJob(page,job.id,j=>j.report.verified>0,'saved segment before hard stop');
  assert.equal(running.status,'running');
  const stopped = once(app.child,'exit');
  app.child.kill('SIGKILL');
  await stopped;
  await page.close();

  app = await launch('restart');
  page = await open(app);
  const [recovered] = (await state(page)).jobs;
  assert.equal(recovered.status,'paused');
  assert.ok(recovered.report.saved>=running.report.verified);
  await click(page,'Edit settings');
  await dialog(page).locator('[name=crf]').fill('24');
  await click(dialog(page),'Save settings');
  await page.locator('#dialog-error').filter({hasText:/Start over/}).waitFor();
  await click(dialog(page),'Cancel');
  await click(page,'Resume');
  const done = await waitForJob(page,job.id,j=>j.status==='finished','resume after hard stop');
  assert.ok(done.report.reused>=running.report.verified);
  assert.equal(done.report.saved,0);
  await downloaded(page,job.id,source,384);
  await quit(page,app);
  console.log('PASS stale edit blocked, hard stop, saved segments protected and reused, 384 decoded frames and matching AAC');
}

async function checkTypography(page) {
  const {weights, fallback} = await page.evaluate(async () => {
    await document.fonts.ready;
    const family = 'Iosevka Charon Mono';
    const weights = [...document.fonts]
      .filter(face=>face.family.includes(family) && face.status==='loaded')
      .map(face=>Number(face.weight)).sort();
    const fallback = [...document.querySelectorAll('body,h1,.mono,button,input,select,textarea')]
      .filter(el=>!getComputedStyle(el).fontFamily.split(',')[0].includes(family))
      .map(el=>el.tagName);
    return {weights, fallback};
  });
  assert.deepEqual(weights,[400,500,700],'Embedded dashboard fonts did not load');
  assert.deepEqual(fallback,[],'Unexpected dashboard font family');
}

async function widths(page) {
  for (const [width, colorScheme] of [[1366,'light'],[768,'dark'],[390,'dark'],[320,'light']]) {
    await page.setViewportSize({width,height:820});
    await page.emulateMedia({colorScheme});
    for (const name of ['Workers','Matrix','Timing','Events','Queue']) {
      await click(page,name);
      await fits(page,width,name);
      if (name==='Timing') {
        assert.ok(await page.locator('.table-box').evaluate(el=>el.scrollWidth<=el.clientWidth+1),
          `Timing columns cut off at ${width}px`);
      }
    }
    await click(page,'Add videos');
    await dialog(page).locator('summary').click();
    await checkTypography(page);
    await fits(page,width,'Add videos');
    await click(dialog(page),'Cancel');
    await click(page,'Workers');
    await click(page,'Pair worker');
    await fits(page,width,'Pair worker');
    await click(dialog(page),'Cancel');
    console.log(`PASS ${width}px ${colorScheme} · five views and dialogs`);
  }
}

async function connectionTest(source) {
  const app = await launch('connection');
  const context = await browser.newContext({viewport:{width:360,height:660}});
  const page = await connect(await context.newPage(),app);
  const other = await context.newPage();
  await other.addInitScript(()=>{
    Object.defineProperty(window,'sessionStorage',{get(){throw new DOMException('Denied','SecurityError');}});
  });
  await connect(other,app);
  await click(other,'Use dark theme');
  await choose(other,source);
  const form = dialog(other);
  const quality = form.locator('[name=crf]');
  await quality.fill('23.7');
  await other.route('**/api/workers/saved',route=>route.abort(),{times:1});
  await form.locator('[name=mode]').selectOption('off');
  await click(form,'Retry worker list');
  await form.getByText(/Pair workers from/).waitFor();
  await form.locator('[name=mode]').selectOption('only');
  const loseConnection = async tab => {
    await tab.route('**/api/state',route=>route.abort());
    await tab.evaluate(()=>document.dispatchEvent(new Event('visibilitychange')));
    await tab.locator('#connection.lost').waitFor({state:'attached'});
  };
  await loseConnection(other);
  await form.locator('#dialog-offline').waitFor();
  assert.ok(await button(form,'Start encoding').isDisabled());
  await fits(other,360,'Connection lost during editing');
  await other.unroute('**/api/state');
  await click(form,'Retry now');
  await form.locator('#dialog-offline').waitFor({state:'hidden'});
  assert.equal(await quality.inputValue(),'23.7');
  assert.equal(await form.locator('.file').count(),1);
  assert.ok(await button(form,'Start encoding').isEnabled());
  await loseConnection(page);
  assert.ok(await button(page,'Add videos').isDisabled());
  assert.ok(await button(page,'Quit Ferris Swarm').isDisabled());
  await page.unroute('**/api/state');
  await click(page,'Retry connection');
  await page.getByText('Connected',{exact:true}).waitFor();
  await quit(page,app);
  await other.getByText('Ferris Swarm has stopped',{exact:true}).waitFor();
  assert.ok(!await form.isVisible());
  assert.equal(await other.locator('nav button').count(),0);
  await context.close();
  console.log('PASS blocked session storage, offline actions, retry with file and draft intact, shutdown across tabs');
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
  await page.locator('.job').first().locator('[data-act=expand]:focus').waitFor();
  assert.equal((await state(page)).jobs.length,5);
  assert.ok(fs.existsSync(original) && fs.existsSync(other));
  await interruptedBatchTest(client,page,other);
  await trackTest(page,other);
  await correctionTest(client,page,other);
  await quit(page,client);
  await restartTest(original);
  await connectionTest(other);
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
