import {$, api, download, icon, inProgress, notify, readyToStart, saveTabValue, setNames, tabValue, workerName} from './ui.js';
import * as views from './views.js';
import {forms} from './forms.js';

const main = $('#main');
const modal = $('#modal');
const nav = $('nav');
const banner = $('#alert');
const retry = $('#reconnect');
const status = $('#connection');
const quit = $('[data-act=quit]');
const theme = $('[data-act=theme]');
const darkMode = matchMedia('(prefers-color-scheme: dark)');
function locationState(saved = {}) {
  const jobId = id => typeof id === 'string' ? id : '';
  return {
    page: Object.hasOwn(views.pages,saved.page) ? saved.page : 'queue',
    finished:saved.finished === true, expanded:jobId(saved.expanded),
    timingId:jobId(saved.timingId), eventId:jobId(saved.eventId), issues:saved.issues === true
  };
}
const saved = history.state?.workspace || {};
const view = {
  ...locationState(saved),
  peers:null, probing:false, peerError:''
};
let data, previous = '', closed = false, disconnected = false, lastPosition = '';
let nextPoll, nextWorkers, pollNumber = 0, probeNumber = 0;
let appearance = tabValue('appearance') || '';
const dialogs = forms(()=>data, changed);
const busy = new Set();
let tabs;
try {
  tabs = new BroadcastChannel('ferris-swarm');
  tabs.onmessage = e => { if (e.data === 'stopped') endSession(); };
} catch { /* Storage restrictions may also disable cross-tab messages. */ }

function applyTheme() {
  const dark = appearance ? appearance === 'dark' : darkMode.matches;
  document.documentElement.style.colorScheme = dark ? 'dark' : 'light';
  theme.innerHTML = icon(dark ? 'sun':'moon',18);
  theme.title = dark ? 'Use light theme' : 'Use dark theme';
  theme.setAttribute('aria-label',theme.title);
}

// Keep a navigation entry per view. Filters and live status update the same
// entry so Back never steps through polls, and the URL stays free of job data.
function remember(push = false) {
  const workspace = {...locationState(view), pending:data.jobs.some(j=>j.status !== 'finished')};
  const position = JSON.stringify(workspace);
  if (!push && position === lastPosition) return;
  if (push) history.pushState({workspace},'');
  else history.replaceState({workspace},'');
  lastPosition = position;
}

function reconcileSelection() {
  for (const key of ['expanded','timingId','eventId']) {
    if (view[key] && !data.jobs.some(j=>j.id===view[key])) view[key] = '';
  }
  const expanded = data.jobs.find(j=>j.id===view.expanded);
  if (expanded) view.finished = expanded.status === 'finished';
  if (!data.jobs.length) view.finished = false;
}

function go(page, scope) {
  const focused = view.page;
  view.page = page;
  if (scope && page === 'timing') view.timingId = scope;
  if (scope && page === 'events') {
    view.eventId = scope;
    view.issues = false;
  }
  if (page !== focused) remember(true);
  if (page === 'workers') probe(true);
  else {
    ++probeNumber;
    clearTimeout(nextWorkers);
    view.probing = false;
  }
  draw(true);
  if (page !== focused) scrollTo(0,0);
}

// A poll can replace the button that opened a dialog before the browser
// restores focus. Keep a locator, and a nearby row if the job disappears.
function focusReturn() {
  const active = document.activeElement;
  if (!main.contains(active)) return;
  let selector;
  if (active.dataset.act) {
    selector = `[data-act="${CSS.escape(active.dataset.act)}"]`;
    if (active.dataset.id != null) selector += `[data-id="${CSS.escape(active.dataset.id)}"]`;
  } else if (active.id) selector = '#'+CSS.escape(active.id);
  else if (active.matches('summary')) selector = `details[data-version="${CSS.escape(active.parentElement.dataset.version)}"] summary`;
  if (!selector) return;
  const row = active.closest('[data-job]');
  const job = row?.dataset.job;
  const index = row ? [...main.querySelectorAll('[data-job]')].indexOf(row) : -1;
  return () => {
    if (closed || modal.open || document.activeElement !== document.body) return;
    const parent = job ? $(`[data-job="${CSS.escape(job)}"]`,main) : main;
    let control = parent && $(selector,parent);
    if (job && (!control || control.disabled)) {
      const videos = main.querySelectorAll('[data-act=expand]');
      control = (parent && $('[data-act=expand]',parent)) || videos[Math.min(index,videos.length-1)]
        || $('[aria-pressed=true], [data-act=choose]',main);
    }
    control?.focus({preventScroll:true});
  };
}

function draw(force = false) {
  if (!data || closed) return;
  remember();
  const active = document.activeElement;
  // A selection stays focused after the native menu closes. Keep showing
  // fresh receipts in that state without closing a menu still in use.
  if (!force && main.contains(active) && active.matches('select') &&
      CSS.supports('selector(select:open)') && active.matches('select:open')) return;
  for (const button of nav.querySelectorAll('button')) {
    if (button.dataset.id === view.page) button.setAttribute('aria-current','page');
    else button.removeAttribute('aria-current');
  }
  const html = views[view.page](data,view);
  if (!force && html === previous) return;
  previous = html;
  // Polling changes the workspace only. Preserve keyboard focus, scroll and
  // expanded details, and never rebuild the active dialog or its file input.
  const restore = focusReturn();
  const left = $('.table-box',main)?.scrollLeft || 0;
  const open = [...main.querySelectorAll('details[open]')].map(d=>d.dataset.version);
  main.innerHTML = html;
  if (disconnected) {
    for (const button of main.querySelectorAll('button[data-act]')) {
      if (!['nav','expand','filter','inspect','timing','events'].includes(button.dataset.act)) button.disabled = true;
    }
  }
  const table = $('.table-box',main);
  if (table) table.scrollLeft = left;
  for (const details of main.querySelectorAll('details')) details.open = open.includes(details.dataset.version);
  restore?.();
}

function changed(kind) {
  if (closed) return;
  if (kind === 'added') {
    view.finished = false;
    view.expanded = '';
    if (view.page !== 'queue') go('queue');
  }
  if (kind === 'workers') probe(true);
  return refresh();
}

async function probe(reset = false) {
  clearTimeout(nextWorkers);
  if (closed || disconnected || view.page !== 'workers') return;
  // A pairing or address may have changed while we were away. Only periodic
  // updates keep the last results visible while the check is in flight.
  if (reset) {
    view.peers = null;
    view.peerError = '';
  }
  const version = ++probeNumber;
  view.probing = true;
  draw();
  try {
    const peers = await api('workers');
    if (version !== probeNumber) return;
    view.peers = peers;
    view.peerError = '';
  } catch (error) {
    if (version === probeNumber) view.peerError = error.message;
  } finally {
    if (version === probeNumber && !closed) {
      view.probing = false;
      draw();
      nextWorkers = setTimeout(probe,12000);
    }
  }
}

function connection(label, kind, error = '') {
  if (status.textContent !== label) status.textContent = label;
  status.className = kind;
  status.title = label;
  banner.hidden = !error;
  const message = $('[role=alert]',banner);
  if (message.textContent !== error) message.textContent = error;
  const lost = !closed && kind === 'lost';
  if (lost !== disconnected) {
    disconnected = lost;
    retry.hidden = !lost;
    quit.disabled = lost;
    dialogs.setOffline(lost);
    // Redraw from the last snapshot to disable stale actions. Keep the
    // read-only views and unsent form values available during an outage.
    draw(true);
    if (!lost && view.page === 'workers') probe(true);
  }
}

function endSession(locked = false) {
  closed = true;
  clearTimeout(nextPoll);
  clearTimeout(nextWorkers);
  ++probeNumber;
  tabs?.close();
  saveTabValue('session',null);
  history.replaceState(null,'');
  if (modal.open) modal.close();
  nav.replaceChildren();
  quit.hidden = true;
  $('#tip').textContent = '';
  $('#toast').hidden = true;
  data = null;
  document.title = locked ? 'Ferris Swarm' : 'Stopped · Ferris Swarm';
  connection(locked ? 'Locked' : 'Stopped',locked ? 'lost' : '');
  main.innerHTML = locked
    ? `<div class="panel empty">${icon('computer',28)}<h1>Open Ferris Swarm from your applications</h1><p>Use the private launcher to connect this tab to your local dashboard.</p></div>`
    : '<div class="panel empty"><h1>Ferris Swarm has stopped</h1><p>You can close this tab. Reopen the app from your applications to return to the queue.</p></div>';
}

async function refresh() {
  if (closed) return;
  const version = ++pollNumber;
  clearTimeout(nextPoll);
  try {
    const current = await api('state');
    if (closed || version !== pollNumber) return;
    const first = !data;
    for (const job of current.jobs) {
      job.label ||= job.name;
      job.workerIssue = current.worker_issues[job.id];
    }
    const unfinished = new Set(data?.jobs.filter(j=>j.status !== 'finished').map(j=>j.id));
    const completed = current.jobs.filter(job => job.status === 'finished' && unfinished.has(job.id));
    const removedLast = data?.jobs.some(j => j.status === 'finished') && !current.jobs.some(j => j.status === 'finished');
    data = current;
    document.title = views.tabTitle(data.jobs);
    setNames(data.names);
    if (completed.length && !modal.open) notify('Ready to download · '+completed[0].label);
    // Follow the last completion, including a job that finished during reload.
    // Keep an explicitly selected empty queue when nothing has changed.
    const follow = completed.length || (first && (!saved.page || saved.pending));
    if (!data.jobs.length || removedLast) view.finished = false;
    else if (follow && data.jobs.every(j=>j.status === 'finished')) view.finished = true;
    reconcileSelection();
    connection('Connected','live',data.error || '');
    if (first) {
      nav.innerHTML = Object.entries(views.pages).map(([id,name]) =>
        `<button type="button" data-act="nav" data-id="${id}">${name}</button>`).join('');
      quit.hidden = false;
      $('#version').textContent = 'ferris-swarm  v'+data.version;
      $('#tip').textContent = 'Jobs keep running when you close this tab.';
      if (view.page === 'workers') probe();
    }
    draw();
  } catch (error) {
    if (closed || version !== pollNumber) return;
    if (error.status === 403) {
      endSession(true);
    } else {
      console.warn('Dashboard unavailable',error.message);
      document.title = 'Reconnecting · Ferris Swarm';
      connection('Reconnecting','lost','Connection lost. Retrying automatically. If Ferris Swarm stopped, reopen it from your applications.');
      if (!data) main.innerHTML = '<div class="panel empty"><h2>Waiting for Ferris Swarm</h2><p>Reopen the app from your applications if the service has stopped.</p></div>';
    }
  } finally {
    if (!closed && version === pollNumber) {
      nextPoll = setTimeout(refresh, document.hidden ? 5000 : data?.jobs.some(j => inProgress(j) || j.status==='queued') ? 650 : 2700);
    }
  }
}

retry.addEventListener('click',refresh);

function reveal(id) {
  view.finished = data.jobs.find(j=>j.id===id)?.status==='finished';
  view.expanded = id;
  go('queue');
  const row = $(`[data-job="${CSS.escape(id)}"]`,main);
  row?.scrollIntoView({block:'nearest'});
  $('.title',row || main)?.focus({preventScroll:true});
}

async function command(job, action) {
  await api('jobs/'+job.id,'POST',{action},{revision:job.revision});
  await refresh();
}

async function startReady() {
  const ready = data.jobs.filter(readyToStart);
  let started = 0, failure;
  for (const job of ready) {
    try {
      await api('jobs/'+job.id,'POST',{action:'start'},{revision:job.revision});
      started++;
    } catch (err) {
      failure ??= err.message;
      // Continue past a rejected row. A lost connection affects the entire queue.
      if (!err.status || err.status === 403) break;
    }
  }
  await refresh();
  if (failure) notify(`${started} of ${ready.length} jobs submitted. ${failure}`);
}

async function handle(act,id) {
  const job = data.jobs.find(j => j.id === id);
  switch (act) {
    case 'nav': go(id); break;
    case 'filter': view.finished = id === 'finished'; view.expanded = ''; draw(true); break;
    case 'expand': view.expanded = view.expanded === id ? '' : id; draw(true); break;
    case 'inspect': reveal(id); break;
    case 'timing': case 'events': go(act,id); break;
    case 'add': dialogs.add(); break;
    case 'reuse': if (job) dialogs.add([],job); break;
    case 'choose': dialogs.choose(); break;
    case 'edit': if (job) dialogs.edit(job); break;
    case 'download': download(id); break;
    case 'start': case 'pause': await command(job,act); break;
    case 'start-all': await startReady(); break;
    case 'limit': await api('queue','POST',{limit:data.limit+Number(id)}); await refresh(); break;
    case 'cancel':
      dialogs.confirm('Cancel encoding?',`Stop “${job.label}” and keep its verified segments for a later retry.`,
        'Cancel job',() => command(job,'cancel'));
      break;
    case 'remove':
      dialogs.confirm('Remove this job?',`Remove “${job.label}” and its stored files${job.status === 'finished' ? ', including the finished video' : ''}? Your original video and any downloads stay on disk.`,
        'Remove job',async () => {
          await api('jobs/'+id,'DELETE',undefined,{revision:job.revision});
          await refresh();
          notify('Job removed.');
        });
      break;
    case 'refresh': await probe(true); break;
    case 'cpu-slots': dialogs.cpuSlots(); break;
    case 'share': dialogs.share(); break;
    case 'pair': dialogs.pair(id); break;
    case 'copy': await dialogs.copy(); break;
    case 'rename': dialogs.rename(id); break;
    case 'stop-share':
      dialogs.confirm('Stop this worker?','Connected clients will lose their current attempts on this worker. Saved pairings are kept.',
        'Stop worker',async () => {
          await api('share','DELETE');
          await changed('workers');
          notify('Worker stopped.');
        });
      break;
    case 'forget':
      dialogs.confirm('Forget this worker?',`Remove the saved connection to “${workerName(id)}” from this computer? Running jobs may still finish. You will need a pairing code to reconnect.`,
        'Forget worker',async () => {
          await api('workers/forget','POST',{id});
          await changed('workers');
          notify('Pairing removed from this computer.');
        });
      break;
    case 'quit':
      dialogs.confirm('Quit Ferris Swarm?','Pause active encodes, keep saved segments, and stop the dashboard and any worker started here. Close just the tab to leave them running.',
        'Quit Ferris Swarm',async () => {
          await api('quit','POST');
          tabs?.postMessage('stopped');
          endSession();
        });
      break;
  }
}

document.addEventListener('click',async e => {
  const target = e.target.closest('button[data-act]');
  if (!target || modal.contains(target)) return;
  $('#toast').hidden = true;
  const {act,id=''} = target.dataset;
  if (act === 'theme') {
    appearance = document.documentElement.style.colorScheme === 'dark' ? 'light':'dark';
    saveTabValue('appearance',appearance);
    applyTheme();
    return;
  }
  const key = act+':'+id;
  if (!data || closed || busy.has(key)) return;
  busy.add(key);
  const restore = focusReturn();
  try {
    await handle(act,id);
    if (restore && modal.open) modal.addEventListener('close',restore,{once:true});
  } catch (err) { notify(err.message); refresh(); }
  finally { busy.delete(key); }
});
main.addEventListener('change',e => {
  if (e.target.id === 'scope') {
    if (view.page === 'timing') view.timingId = e.target.value;
    if (view.page === 'events') view.eventId = e.target.value;
  }
  if (e.target.id === 'issues') view.issues = e.target.checked;
  draw(true);
});
window.addEventListener('popstate',e => {
  if (!data || closed || !e.state?.workspace) return;
  // Back and Forward leave the old view's form behind. Never interrupt an
  // upload or a submitted action just because history changed.
  dialogs.dismissIdle();
  Object.assign(view,locationState(e.state.workspace));
  lastPosition = JSON.stringify(e.state.workspace);
  reconcileSelection();
  go(view.page);
});
document.addEventListener('visibilitychange',() => { if (!document.hidden) refresh(); });
// A successful attachment goes straight to the browser download manager.
// Only a failed request navigates the hidden form target to a response.
$('#download-result').addEventListener('load', e => {
  const doc = e.target.contentDocument;
  if (closed || doc?.URL === 'about:blank') return;
  let message;
  try { message = JSON.parse(doc.body.textContent).error; } catch { /* connection lost */ }
  notify(message || 'Download failed. Check the connection and try again.');
  refresh();
});
darkMode.addEventListener('change',applyTheme);
quit.innerHTML = icon('power',17);
applyTheme();
refresh();
