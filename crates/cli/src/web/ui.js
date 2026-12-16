// Shared formatting and the authenticated, same-origin browser transport.
export const $ = (selector, parent = document) => parent.querySelector(selector);
export const esc = value => String(value ?? '').replace(/[&<>"']/g, c => ({
  '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'
})[c]);

const shapes = {
  add:'M5 12h14M12 5v14', minus:'M5 12h14', close:'M6 6l12 12M18 6 6 18',
  arrow:'M4 12h16m-6-6 6 6-6 6', down:'M12 4v13m-6-6 6 6 6-6M5 21h14',
  moon:'M20 14A9 9 0 0 1 10 4 9 9 0 1 0 20 14Z',
  sun:'M12 2v2m0 16v2M2 12h2m16 0h2M5 5l1.5 1.5m11 11L19 19M5 19l1.5-1.5m11-11L19 5M16.5 12a4.5 4.5 0 1 1-9 0 4.5 4.5 0 1 1 9 0',
  upload:'M12 15V3m-5 5 5-5 5 5M4 15v4a1 1 0 0 0 1 1h14a1 1 0 0 0 1-1v-4',
  pause:'M8 5v14m8-14v14', play:'M6 4v16l13-8Z',
  check:'m4 12 5 5L20 6',clock:'M12 7v5l3 2M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0',
  film:'M3 4h18v16H3zM8 4v16m8-16v16M3 9h5m8 0h5M3 15h5m8 0h5',
  server:'M3 4h18v6H3zM3 14h18v6H3zM7 7h.5M7 17h.5',
  computer:'M4 4h16a1 1 0 0 1 1 1v11H3V5a1 1 0 0 1 1-1M9 20h6m-3-4v4',
  remove:'M4 6h16m-13 0 1 14h8l1-14M9 6V3h6v3M10 10v6m4-6v6',
  alert:'M12 7v6m0 3h.1M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0',
  edit:'M14 5l5 5M4 20l5-1L21 7a2 2 0 0 0 0-3l-1-1a2 2 0 0 0-3 0L5 15z',
  stop:'M5 5h14v14H5z',power:'M12 2v10M6 5a9 9 0 1 0 12 0',
  refresh:'M20 10a8 8 0 1 0-.5 6M20 4v6h-6',copy:'M8 8h12v13H8zM4 16V3h12',
  connect:'M10 13a4 4 0 0 0 6 0l4-4a4.25 4.25 0 0 0-6-6l-2 2M14 11a4 4 0 0 0-6 0l-4 4a4.25 4.25 0 0 0 6 6l2-2',
  grid:'M4 4h16v16H4zM4 12h16M12 4v16',events:'M8 5h13M8 12h13M8 19h13M3 5h.1M3 12h.1M3 19h.1',
  chevron:'m6 9 6 6 6-6',
  folder:'M3 6a1 1 0 0 1 1-1h6l2 2h8a1 1 0 0 1 1 1v11H3zM3 10h18',
};
export const icon = (name, size = 16) => name
  ? `<svg width="${size}" height="${size}" viewBox="0 0 24 24" fill="${name === 'play' ? 'currentColor' : 'none'}" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="${shapes[name]}"/></svg>` : '';
export const btn = (act, label, mark, id = '', kind = '') =>
  `<button type="button" class="btn ${kind}" data-act="${act}" data-id="${esc(id)}">${icon(mark)}${esc(label)}</button>`;
export const square = (act, label, mark, id = '', kind = '') =>
  `<button type="button" class="square ${kind}" data-act="${act}" data-id="${esc(id)}" title="${esc(label)}" aria-label="${esc(label)}">${icon(mark,17)}</button>`;
export const option = (value, label, current) =>
  `<option value="${esc(value)}" ${current === value ? 'selected' : ''}>${esc(label)}</option>`;
// Keep scene numbers, duplicate suffixes and the extension visible in tight
// rows. Both halves still form the complete filename for assistive technology.
export function filename(name) {
  const chars = Array.from(name);
  const tail = chars.splice(-11).join('');
  return `<span class="filename" title="${esc(name)}"><span class="truncate">${esc(chars.join(''))}</span><span>${esc(tail)}</span></span>`;
}
export function trackWarning(video) {
  return video.track_count > 1 ? `Only the first of ${video.track_count} video tracks is included in the MKV. Keep the original for the other tracks.` : '';
}
export const codecs = {
  'svt-av1': {name:'SVT-AV1', description:'AV1', max:13, preset:6},
  'aom-av1': {name:'AOM-AV1', description:'AV1', max:8, preset:4},
  'x264': {name:'x264', description:'H.264', max:9, preset:5},
  'x265': {name:'x265', description:'HEVC', max:9, preset:5}
};
export const modes = {only:'This computer only', auto:'Prefer paired workers', on:'This computer and paired workers', off:'Paired workers only'};
const presets = ['Ultrafast','Superfast','Very fast','Faster','Fast','Medium','Slow','Slower','Very slow','Placebo'];
export function presetLabel(codec, value) {
  const spec = codecs[codec];
  const label = codec.startsWith('x') ? presets[value]
    : value === 0 ? 'Slowest' : value === spec.max ? 'Fastest' : value === spec.preset ? 'Default' : '';
  return label ? `${value} · ${label}` : String(value);
}
export const inProgress = j => ['running','pausing','canceling'].includes(j.status);
export const readyToStart = job => job.status === 'ready' && !job.workerIssue;
export const bytes = n => {
  if (!Number.isFinite(n)) return '—';
  const index = Math.max(0, Math.min(4, Math.floor(Math.log2(n || 1)/10)));
  return `${Number((n / 1024**index).toFixed(index ? 1 : 0))} ${['B','KiB','MiB','GiB','TiB'][index]}`;
};
export const clock = seconds => {
  if (seconds == null || !Number.isFinite(seconds)) return '—';
  const s = Math.max(0,Math.round(seconds));
  const pad = n => String(n).padStart(2,'0');
  return [s >= 3600 ? Math.floor(s/3600) : null, pad(Math.floor(s/60)%60),pad(s%60)].filter(n => n != null).join(':');
};
export const count = n => Number(n).toLocaleString();
const uuid = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i;
let names = new Map();
export function setNames(labels) {
  // A local alias is editable. Distinguish machines with the same name
  // wherever the user chooses a target or confirms removing a pairing.
  names = new Map(Object.entries(labels));
  const counts = new Map([['this computer',1]]);
  for (const label of names.values()) {
    const key = label.toLowerCase();
    counts.set(key,(counts.get(key) || 0)+1);
  }
  for (const [id,label] of names) {
    if (counts.get(label.toLowerCase()) > 1) names.set(id,`${label} (${uuid.test(id) ? id.slice(0,8) : id})`);
  }
}
export const workerName = key => key === 'local' ? 'This computer' :
  names.get(key) || (uuid.test(key) ? 'Worker '+key.slice(0,8) : key);
export function eventText(message) {
  // Reports keep the stable ID. Resolve it at display time, just like Matrix
  // and Timing, so a rename updates earlier events too.
  if (message.startsWith('Selected ')) {
    const ids = message.slice('Selected '.length).split(', ');
    return 'Selected '+ids.map(id=>id === 'local' ? 'this computer' : workerName(id)).join(', ');
  }
  return message.replace(/^(.+?)(?= (?:verified segment |failed segment |is busy ·|unavailable ·|excluded ·))/,workerName);
}
export const ratio = (done,total) => total > 0 ? Math.min(100,Math.floor(100*done/total)) : 0;
export const track = (percent, kind = '') =>
  `<div class="track ${kind}" aria-hidden="true"><span style="width:${percent}%"></span></div>`;

let timer;
export function notify(message) {
  const node = $('#toast');
  node.textContent = message;
  node.hidden = false;
  clearTimeout(timer);
  timer = setTimeout(() => { node.hidden = true; }, 3600);
}

// The launch key also works in memory when the browser blocks web storage.
// Never put it in history state or query parameters.
export function tabValue(key) {
  try { return sessionStorage.getItem(key); } catch { return null; }
}
export function saveTabValue(key, value) {
  try {
    if (value == null) sessionStorage.removeItem(key);
    else sessionStorage.setItem(key,value);
  } catch { /* A private launcher can reconnect the next document. */ }
}
const initial = location.hash.slice(1);
if (location.hash) history.replaceState(null,'',location.pathname);
const session = /^[0-9a-f]{32}$/.test(initial) ? initial : tabValue('session');
if (session) saveTabValue('session',session);
const auth = {'X-Ferris-Session':session || ''};

function failure(status, text) {
  let detail;
  try { detail = JSON.parse(text).error; } catch { /* framework error */ }
  const e = new Error(detail || (status === 422 ? 'Check the settings and try again.' :
    status ? `Request failed (HTTP ${status}).` : 'Lost connection to Ferris Swarm.'));
  e.status = status;
  return e;
}

export async function api(path, method = 'GET', payload, {signal,revision} = {}) {
  const timeout = AbortSignal.timeout(path === 'state' ? 10000 : 35000);
  const headers = {...auth,'Content-Type':'application/json'};
  if (revision != null) headers['X-Ferris-Revision'] = String(revision);
  const response = await fetch('/api/'+path, {
    method, cache:'no-store', headers,
    body: payload === undefined ? undefined : JSON.stringify(payload),
    signal: signal ? AbortSignal.any([signal, timeout]) : timeout
  });
  if (!response.ok) throw failure(response.status, await response.text());
  return response.status === 204 ? undefined : response.json();
}

export async function upload(file, settings, start, signal, progress) {
  const job = {name:file.name,size:file.size,settings,start};
  await api('jobs/check','POST',job,{signal});
  signal.throwIfAborted();
  const body = new FormData();
  body.append('job',JSON.stringify(job));
  body.append('video',file);
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open('POST','/api/jobs');
    xhr.setRequestHeader('X-Ferris-Session',session);
    const abort = () => xhr.abort();
    signal.addEventListener('abort',abort,{once:true});
    xhr.upload.onprogress = event => {
      if (event.lengthComputable) progress(ratio(event.loaded,event.total));
    };
    xhr.onloadend = () => signal.removeEventListener('abort',abort);
    xhr.onabort = () => reject(new DOMException('Upload canceled.','AbortError'));
    xhr.onerror = () => reject(failure(0,''));
    xhr.onload = () => {
      if (xhr.status !== 200) return reject(failure(xhr.status,xhr.responseText));
      try { resolve(JSON.parse(xhr.responseText)); }
      catch { reject(new Error('Could not confirm the upload. Check the queue before trying again.')); }
    };
    xhr.send(body);
  });
}

export function download(id) {
  const form = document.createElement('form');
  form.method = 'post';
  form.action = '/download/'+encodeURIComponent(id);
  form.target = 'download-result';
  const key = document.createElement('input');
  key.type = 'hidden';
  key.name = 'session';
  key.value = session;
  form.append(key);
  document.body.append(form);
  form.submit();
  setTimeout(() => form.remove(),1000);
}
