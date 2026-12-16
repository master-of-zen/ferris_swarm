import {$, esc, icon, btn, square, option, bytes, count, clock, workerName, eventText, ratio, track, modes, codecs, inProgress, readyToStart, presetLabel, filename, trackWarning} from './ui.js';

export const pages = {queue:'Queue', workers:'Workers', matrix:'Matrix', timing:'Timing', events:'Events'};
const stamps = {
  needs_settings:['Review','alert'],
  ready:['Ready','play'], queued:['Queued','clock'], running:['Encoding','play'],
  pausing:['Pausing','pause'], paused:['Paused','pause'], canceling:['Stopping','stop'],
  canceled:['Canceled','close'], failed:['Failed','alert'], finished:['Finished','check'],
  offline:['Offline','alert'], busy:['Busy','clock'], unpaired:['Unpaired','connect']
};
function badge(state) {
  const [label, mark] = stamps[state];
  return `<span class="status ${state}">${icon(mark,13)}${label}</span>`;
}
const stat = (label, value) =>
  `<div class="stat"><div class="label">${label}</div><div class="mono">${esc(value)}</div></div>`;
const link = (act, label, id = '') =>
  `<button type="button" class="link" data-act="${act}" data-id="${esc(id)}">${label}${icon('arrow',15)}</button>`;
const empty = (mark, title, subtitle, action = '') =>
  `<div class="panel empty">${icon(mark,30)}<h2>${title}</h2><p>${subtitle}</p>${action}</div>`;
const jobLink = job =>
  `<button type="button" class="link title" data-act="inspect" data-id="${job.id}" aria-label="${esc(job.label)}">${filename(job.label)}</button>`;
const newestFirst = (a,b) => (b.stopped ?? b.created) - (a.stopped ?? a.created);
const scope = (jobs, selected, all = false) =>
  `<label class="row scope">File<select id="scope">${all ? option('','All videos',selected) : ''}
  ${jobs.map(j => option(j.id,j.label,selected)).join('')}</select></label>`;
const codecList = caps => !caps ? '' :
  `<div class="chips">${Object.keys(caps.capabilities.encoder_versions).map(c => `<span class="chip">${esc(codecs[c]?.name || c)}</span>`).join('')}</div>`;
function slots(caps) {
  const {total_slots: total, free_slots: free} = caps.capacity;
  const blocks = Array.from({length: Math.min(12,total)}, (_,i) =>
    `<i class="${i < Math.ceil((total-free)*Math.min(12,total)/total) ? 'used':''}"></i>`).join('');
  return `<div class="slot-block"><div class="slots" aria-hidden="true">${blocks}</div><span class="mono dim">${free}/${total} slots free</span></div>`;
}

function segment(id, slot, owner) {
  const frames = `${count(slot.frame)} / ${count(slot.expected)} frames`;
  const speed = slot.frame === slot.expected ? 'Checking' : slot.fps ? slot.fps.toFixed(1)+' fps' : slot.frame ? 'Encoding' : 'Starting';
  return `<div class="segment mono">
    <b>Segment ${Number(id)+1}</b>${owner}
    <div class="frames">${frames}${track(ratio(slot.frame,slot.expected))}</div>
    <span>${speed}</span>
  </div>`;
}

function assignments(data, id) {
  const live = data.jobs.flatMap(job =>
    Object.entries(job.report.active)
      .filter(([,slot]) => slot.worker === id)
      .map(([chunk,slot]) => segment(chunk,slot,jobLink(job))));
  if (!live.length) return '';
  return `<div class="wide stack assignments">
    <h3>Active segments in this queue</h3>${live.join('')}
  </div>`;
}

function machine(data, compact) {
  const caps = data.local;
  const details = caps ? `${caps.capacity.total_slots} CPU slots · ${caps.capabilities.cpu_pool.threads_per_slot} threads per slot` : 'Media tools unavailable';
  return `<section class="panel inset stack">
    <div class="machine">
      <div class="chip-icon">${icon('computer',23)}</div>
      <div class="grow"><h2 class="subhead">This computer ${caps ? '<span class="dot"></span>' : ''}</h2>
        <div class="small dim">${details}</div>
      </div>
      ${caps ? slots(caps) : ''}${codecList(caps)}
      ${compact ? link('nav','Manage workers','workers') : caps ? btn('cpu-slots','Set CPU limit','edit','','small') : ''}
    </div>
    ${compact || !caps ? '' : versions(caps, 'local') + assignments(data,'local')}
  </section>`;
}

function actions(job) {
  const {id,status} = job;
  const action = (act,label,mark,style = '') => btn(act,label,mark,id,'small '+style);
  const edit = square('edit','Edit settings','edit',id);
  const remove = square('remove','Remove job','remove',id,'danger');
  const cancel = square('cancel','Cancel job','stop',id,'danger');
  if (job.workerIssue) return action('edit','Edit settings','edit','primary') + remove;
  switch (status) {
    case 'needs_settings': return action('edit','Fix settings','edit','primary') + remove;
    case 'ready': return action('start','Start','play','primary') + edit + remove;
    case 'running':
    case 'queued': return action('pause','Pause','pause') + cancel;
    case 'paused': return action('start','Resume','play') + edit + remove;
    case 'failed':
    case 'canceled': return action('start','Retry','refresh') + edit + remove;
    case 'finished': return action('download','Download','down') + remove;
    default: return '<span class="small dim">Saving…</span>';
  }
}

function performance(job) {
  const report = job.report;
  const active = Object.values(report.active);
  const live = active.reduce((n,a) => n+a.frame,0);
  const completed = report.verified_frames + live;
  const pct = job.status === 'finished' ? 100 : Math.min(99,ratio(completed,report.frames));
  // FFmpeg often finishes short segments before its first positive FPS sample.
  // Fall back to measured throughput for this run, excluding saved segments.
  const elapsed = job.started ? Math.max(0, ((job.stopped ?? Date.now())-job.started)/1000) : 0;
  const fresh = Math.max(0,report.verified_frames-report.reused_frames);
  const average = elapsed > 0 ? fresh/elapsed : 0;
  const current = active.reduce((n,a) => n+a.fps,0);
  const speed = current || average;
  const remaining = job.status === 'running' && speed > 0 ? Math.ceil((report.frames-completed)/speed) : 0;
  return {pct,elapsed,speed,average,current,eta:remaining > 0 ? clock(remaining) : ''};
}

export function tabTitle(jobs) {
  const active = jobs.filter(inProgress);
  const failed = jobs.filter(j => j.status === 'failed' && !j.workerIssue).length;
  const review = jobs.filter(j => j.workerIssue || j.status === 'needs_settings' || (j.status === 'finished' && j.error)).length;
  const label = active.length > 1 ? active.length+' active'
    : active.length ? performance(active[0]).pct+'% '+stamps[active[0].status][0]
    : failed ? failed+' failed'
    : review ? review+' to review'
    : jobs.length && jobs.every(j=>j.status === 'finished') ? 'Finished' : '';
  return label ? label+' · Ferris Swarm' : 'Ferris Swarm';
}

function sizeChange(job) {
  const difference = job.output_bytes - job.bytes;
  if (!difference) return 'Same size';
  const percent = Math.abs(difference) * 100 / job.bytes;
  const amount = percent < 0.1 ? '<0.1' : count(Math.round(percent * 10)/10);
  return `${amount}% ${difference > 0 ? 'larger' : 'smaller'}`;
}

function inspector(job,metrics) {
  const {report:r, video:v, settings:s} = job;
  const active = Object.entries(r.active);
  const {elapsed,average,eta} = metrics;
  return `<div class="inspector stack">
    <div><h2 class="subhead wrap">${esc(job.label)}</h2>
      ${job.label !== job.name ? `<p class="dim small wrap">Original file · ${esc(job.name)}</p>` : ''}
      <p class="dim small">${esc(modes[s.mode])}${s.workers.length ? ' · '+esc(s.workers.map(workerName).join(', ')) : ''}</p></div>
    <div class="stats">
      ${stat('Source',`${v.codec} · ${r.width || v.width}×${r.height || v.height}`)}
      ${stat('Output',`${codecs[s.codec].name} · CRF ${s.crf}`)}
      ${stat('Speed preset',presetLabel(s.codec,s.preset))}
      ${stat('Pixel format',r.format || s.pixel_format || v.format)}
      ${stat('Verified frames',`${count(r.verified_frames)} / ${r.frames ? count(r.frames):'—'}`)}
      ${stat('Segments',`${r.verified} / ${r.total ?? '—'}${r.reused ? ' · '+r.reused+' reused' : ''}`)}
      ${r.saved ? stat('Pending recheck',count(r.saved)+' saved') : ''}
      ${job.started ? stat('Run time',clock(elapsed)) : ''}
      ${average ? stat('Run average',average.toFixed(1)+' fps') : ''}
      ${eta ? stat('Estimated time left',eta) : ''}
      ${r.scanned && !r.total ? stat('Scanned frames',count(r.scanned)) : ''}
      ${job.output_bytes ? stat('Source → output',`${bytes(job.bytes)} → ${bytes(job.output_bytes)}`) + stat('Size change',sizeChange(job)) : ''}
    </div>
    ${s.options?.length ? `<div class="stack tight"><span class="label">Encoder options</span><div class="mono small wrap">${s.options.map(esc).join(' · ')}</div></div>` : ''}
    ${active.map(([id,slot]) => segment(id,slot,
      `<span class="truncate" title="${esc(workerName(slot.worker))}">${esc(workerName(slot.worker))}</span>`)).join('')}
    ${r.events[0] ? `<p class="job-note">${esc(eventText(r.events[0].message))}</p>` : ''}
    <div class="inline-actions">${link('events','Events',job.id)}${r.timings.length ? link('timing','Segment timing',job.id) : ''}
      ${r.workers.length ? link('nav','Worker matrix','matrix') : ''}
      ${link('reuse','Reuse settings',job.id)}</div>
  </div>`;
}

function jobRow(job, expanded) {
  const {report:r, settings:s, status} = job;
  const metrics = performance(job);
  const {speed,pct,eta,current} = metrics;
  const detail = status === 'finished' ? (job.error ? 'Check output' : `${bytes(job.output_bytes)} · ${esc(sizeChange(job))}`)
    : status === 'needs_settings' ? 'Upload saved'
    : r.saved ? `${count(r.saved)} saved · ${status === 'running' ? 'Rechecking' : 'Recheck on resume'}`
    : status === 'running' && r.phase === 'Scanning scenes' && r.scanned ? `Scanned ${count(r.scanned)} / ${count(r.frames)}`
    : status === 'running' && r.phase !== 'Encoding' ? esc(r.phase)
    : r.frames ? `${count(r.verified_frames)} / ${count(r.frames)} verified` : '—';
  const duration = job.video.duration == null ? '' : ' · '+clock(job.video.duration);
  return `<article class="job" data-job="${job.id}">
    <div class="qrow">
      <button type="button" data-act="expand" data-id="${job.id}" class="title" aria-expanded="${expanded}" title="${expanded ? 'Hide' : 'Show'} details · ${esc(job.label)}">
        <span class="chip-icon">${icon('film',19)}</span>
        <span class="grow">${filename(job.label)}<small>${bytes(job.bytes)}${duration}</small></span>
        ${icon('chevron',14)}
      </button>
      <div class="format">${codecs[s.codec].name}<small>CRF ${s.crf} · P${s.preset}</small></div>
      <div class="status-wrap">${badge(job.workerIssue ? 'unpaired' : status)}</div>
      <div class="progress">
        <div class="meter" role="progressbar" aria-label="Encode progress for ${esc(job.label)}" aria-valuemin="0" aria-valuemax="100" aria-valuenow="${pct}" title="Includes frames in active segments. Segments are verified before the video is combined.">
          ${track(pct,status === 'paused' ? 'held' : '')}<span class="mono">${pct}%</span>
        </div>
        <small>${detail}</small>
      </div>
      <div class="speed mono">${speed ? speed.toFixed(1)+' fps' : '—'}<small>${eta ? 'ETA '+eta : speed && !current ? 'Run avg.' : ''}</small></div>
      <div class="opts row">${actions(job)}</div>
    </div>
    ${job.video.track_count > 1 ? `<div class="qerror warn">${icon('alert')} ${trackWarning(job.video)}</div>` : ''}
    ${job.workerIssue ? `<div class="qerror warn">${esc(job.workerIssue)} ${link('nav','Manage workers','workers')}</div>` : ''}
    ${job.error && job.error !== job.workerIssue ? `<div class="qerror ${status === 'needs_settings' ? 'warn' : ''}">${esc(job.error)}</div>` : ''}
    ${expanded ? inspector(job,metrics) : ''}
  </article>`;
}

function limit(n) {
  const step = (change,mark,label,disabled) => `<button class="square" type="button" aria-label="${label} concurrent jobs" data-act="limit" data-id="${change}" ${disabled ? 'disabled' : ''}>${icon(mark,15)}</button>`;
  return `<div class="row limit"><span class="dim small">Concurrent jobs</span><div class="step">
    ${step(-1,'minus','Decrease',n <= 1)}<output aria-label="Concurrent job limit">${n}</output>${step(1,'add','Increase',n >= 8)}
  </div></div>`;
}

export function queue(data, view) {
  const jobs = data.jobs;
  const active = jobs.filter(j => j.status !== 'finished');
  const done = jobs.filter(j => j.status === 'finished').sort(newestFirst);
  const selected = view.finished ? done : active;
  const add = btn('add','Add videos','add','','primary');
  const tools = `<div class="tools"><h1>Encode queue</h1>${jobs.length ? add : limit(data.limit)}</div>`;
  if (!jobs.length) return tools + `<div class="landing panel"><div class="empty">
    ${$('#reel').innerHTML}<h2>Drop videos here</h2>
    <p>Choose one or more files to encode to Matroska (.mkv).</p>
    ${btn('choose','Add videos','folder','','primary')}
  </div></div>` + machine(data,true);
  const tab = (label,key,n) => `<button type="button" data-act="filter" data-id="${key}" aria-pressed="${view.finished === (key === 'finished')}">${label} <span class="count">${n}</span></button>`;
  const ready = active.filter(readyToStart).length;
  const filters = `<div class="between">
    <div class="tabs">${tab('In queue','queue',active.length)}${tab('Finished','finished',done.length)}</div>
    <div class="row relax">${!view.finished && ready > 1 ? btn('start-all','Start all ready','play','','small') : ''}${limit(data.limit)}</div></div>`;
  const rows = selected.length ? `<section class="queue panel"><div class="qhead qrow label">
      <span>Video</span><span class="format">Output</span><span>Status</span><span>Progress</span><span class="speed">Speed</span><span></span>
    </div>${selected.map(job => jobRow(job,view.expanded === job.id)).join('')}</section>` :
    view.finished ? empty('film','No finished videos yet','Completed videos will appear here for download.')
    : empty('check','Queue is clear','Add more videos or download your finished encodes.',done.length ? btn('filter','View finished videos','down','finished') : '');
  return tools + filters + rows + machine(data,true);
}
function versions(caps, id) {
  const c = caps.capabilities;
  return `<details class="small" data-version="${esc(id)}">
    <summary>FFmpeg ${esc(c.ffmpeg_version)} · encoder versions</summary>
    <div class="versions mono wrap">${Object.entries(c.encoder_versions)
      .map(([k,v]) => `<div>${esc(codecs[k]?.name || k)} · ${esc(v)}</div>`).join('')}</div>
  </details>`;
}

function peer(row,data) {
  const paired = row.source === 'paired';
  const rename = square('rename','Name worker','edit',row.id);
  const action = paired ? rename+btn('forget','Forget','remove',row.id,'small') :
    row.source === 'mdns' ? btn('pair','Pair','connect',row.endpoint,'small') : rename+'<span class="chip">Static</span>';
  return `<article class="worker">
    <div><h3 class="wrap">${esc(workerName(row.id))} ${badge(row.status)}</h3>
    <small class="mono wrap">${esc(row.endpoint)}</small></div>
    ${row.caps ? codecList(row.caps) : '<span class="chips dim small">'+(row.status === 'unpaired' ? 'Pair to use this worker' : 'Unavailable')+'</span>'}
    <div class="row" style="justify-self:end">${action}</div>
    ${row.caps ? `<div class="wide between">${slots(row.caps)}${versions(row.caps,row.id)}</div>` : ''}
    <div class="wide small dim mono wrap">ID · ${esc(row.id)}</div>
    ${row.error ? `<div class="wide small error wrap">${esc(row.error)}</div>` : ''}
    ${row.source === 'mdns' ? '' : assignments(data,row.id)}
  </article>`;
}

export function workers(data,view) {
  const {share,mdns} = data;
  const peers = view.peers || [];
  const state = view.probing ? 'Checking workers…' : mdns ? 'Saved pairings and LAN discovery' : 'LAN discovery is disabled';
  const rows = peers.length ? `<section class="panel worklist">${peers.map(row => peer(row,data)).join('')}</section>` :
    empty('connect',view.probing ? 'Looking for workers…' : 'No other workers',
      view.probing ? 'Checking saved connections and available machines.' : 'Pair another computer to share the encoding workload.');
  return `<div class="tools"><h1>Workers</h1><div class="row">${square('refresh','Refresh workers','refresh')}${btn('pair','Pair worker','connect','','primary')}</div></div>
    ${machine(data,false)}
    <section class="panel inset sharing">
      <div class="chip-icon">${icon('server',22)}</div>
      <div>
        <h2 class="subhead">${share ? 'Worker running on this computer' : 'Share this computer as a worker'}</h2>
        ${share ? `<p class="wrap mono">${esc(share.endpoint)} · ${share.lan ? 'Network' : 'This computer only'} · ${share.caps.capacity.free_slots}/${share.caps.capacity.total_slots} shared slots free</p>
          ${share.lan ? '' : '<p class="small">To share over the network, stop this worker and select <strong>Allow other computers to connect</strong> when you start it again.</p>'}
          <p class="wrap small">${esc(share.caps.capabilities.worker_id)}</p>` :
          '<p>Let paired clients send video segments here. Local encoding works while sharing is off.</p>'}
      </div>
      <div class="inline-actions">
        ${share ? btn('copy','Copy pairing code','copy')+btn('stop-share','Stop worker','stop') : btn('share','Start worker','play')}
      </div>
    </section>
    <div class="between"><h2>Other workers</h2><span class="dim small">${state}</span></div>
    ${view.peerError ? `<p class="notice">${esc(view.peerError)}</p>` : rows}`;
}

export function matrix(data) {
  const title = '<div class="tools"><h1>Worker matrix</h1></div>';
  const jobs = data.jobs.filter(j => j.report.workers.length || j.report.reused || j.report.verified);
  if (!jobs.length) return title + empty('grid','No segment assignments yet','Start an encode to see which workers process each file.',btn('nav','View queue','arrow','queue'));
  const ids = [...new Set(jobs.flatMap(j => j.report.workers))];
  const head = ids.map(id => `<th><span class="truncate" title="${esc(workerName(id))}">${esc(workerName(id))}</span></th>`).join('');
  const body = jobs.map(job => {
    const r = job.report;
    const cells = ids.map(id => {
      const doing = Object.values(r.active).filter(a => a.worker === id).length;
      const completed = r.contributions[id] || 0;
      return `<td data-label="${esc(workerName(id))}" class="${doing ? 'hot':''}">${doing ? doing+' active · ' : ''}${completed} verified</td>`;
    }).join('');
    return `<tr><td>${jobLink(job)}</td>${cells}<td data-label="Reused">${r.reused}</td><td data-label="Verified">${r.verified} / ${r.total ?? '—'}</td></tr>`;
  }).join('');
  return title+`<div class="panel table-box"><table class="matrix"><thead><tr><th>Video</th>${head}<th>Reused</th><th>Verified</th></tr></thead>
    <tbody>${body}</tbody></table></div>
    <p class="dim small">Verified segments by worker for the latest run. Reused segments come from earlier runs.</p>`;
}

const ms = n => n >= 1000 ? (n/1000).toFixed(2)+' s' : n+' ms';
export function timing(data,view) {
  const jobs = data.jobs.filter(j => j.started || j.report.timings.length || j.id === view.timingId);
  const job = jobs.find(j => j.id === view.timingId) || jobs.find(inProgress) ||
    jobs.filter(j => j.report.timings.length).sort(newestFirst)[0] || jobs.at(-1);
  const title = `<div class="tools"><h1>Segment timing</h1>${job ? scope(jobs,job.id) : ''}</div>`;
  if (!job) return title + empty('clock','No segment timings yet','Start an encode to see transfer and encoding times.',btn('nav','View queue','arrow','queue'));
  if (!job.report.timings.length) {
    const waiting = inProgress(job) || job.status === 'queued';
    const message = waiting ? 'Transfer and encoding times appear after the first new segment finishes.'
      : job.report.reused ? 'Reused segments have no new timing measurements.'
      : 'This run has no verified segments. Open the job to check its status.';
    return title + empty('clock',waiting ? 'Waiting for verified segments' : 'No timings for this run',message,btn('inspect','View job','arrow',job.id));
  }
  const rows = job.report.timings;
  const total = t => t.upload_ms+t.encode_ms+t.download_ms;
  const maximum = Math.max(1,...rows.map(total));
  const stages = [['up','upload_ms','Upload'],['encode','encode_ms','Encode'],['down','download_ms','Download']];
  const body = rows.map(t => {
    const bars = stages.map(([type,field]) => `<i class="${type}" style="width:${100*t[field]/maximum}%"></i>`).join('');
    return `<tr><td class="mono">#${t.chunk+1}</td><td><span title="${esc(workerName(t.worker))}" class="truncate">${esc(workerName(t.worker))}</span></td>
      <td class="num" data-label="Frames">${count(t.frames)}</td><td><div class="bars" aria-hidden="true">${bars}</div></td>
      ${stages.map(([,field,label]) => `<td class="num" data-label="${label}">${ms(t[field])}</td>`).join('')}
      <td class="num" data-label="FPS">${t.fps > 0 ? t.fps.toFixed(1) : '—'}</td><td class="num" data-label="Size">${bytes(t.bytes)}</td></tr>`;
  }).join('');
  return title+`<div class="between small dim"><div class="row relax timing-file">${jobLink(job)}<span>Latest ${rows.length} verified segment${rows.length === 1 ? '' : 's'} · newest first</span></div>
    <div class="row">${stages.map(([type,,label]) => `<span><i class="key ${type}"></i>${label}</span>`).join('')}</div></div>
    <div class="panel table-box"><table class="timing"><thead><tr><th>Segment</th><th>Worker</th><th class="num">Frames</th><th>Duration</th><th class="num">Upload</th><th class="num">Encode</th><th class="num">Download</th><th class="num">FPS</th><th class="num">Size</th></tr></thead>
    <tbody>${body}</tbody></table></div><p class="dim small">This computer encodes locally without transferring segments. Times come from each worker’s receipt.</p>`;
}

export function events(data,view) {
  const entries = data.jobs.filter(j => !view.eventId || view.eventId === j.id)
    .flatMap(j => j.report.events.filter(e => !view.issues || e.issue).map(e => ({event:e,job:j})))
    .sort((a,b) => b.event.time - a.event.time).slice(0,200);
  const title = `<div class="tools"><h1>Events</h1>
    <label class="check"><input type="checkbox" id="issues" ${view.issues ? 'checked' : ''}>Issues only</label>
    ${data.jobs.length ? scope(data.jobs,view.eventId,true) : ''}</div>`;
  const list = entries.map(({event:e,job}) =>
    `<div class="event"><time title="${esc(new Date(e.time).toLocaleString())}">${esc(new Date(e.time).toLocaleTimeString([], {hour12:false}))}</time>
      ${jobLink(job)}<span class="message wrap ${e.issue?'error':''}">${esc(eventText(e.message))}</span></div>`).join('');
  return title+(list ? `<div class="timeline panel">${list}</div><p class="dim small">Most recent 80 events per video · up to 200 shown.</p>` :
    empty('events',view.issues ? 'No issues recorded' : 'No events yet','Job activity, interruptions and retries appear here.'));
}
