import {$, api, download, icon, inProgress, notify, setNames} from './ui.js';
import * as views from './views.js';
import {forms} from './forms.js';

const main = $('#main');
const modal = $('#modal');
const nav = $('nav');
const banner = $('#alert');
const status = $('#connection');
const quit = $('[data-act=quit]');
const theme = $('[data-act=theme]');
const darkMode = matchMedia('(prefers-color-scheme: dark)');
const saved = sessionStorage.getItem('page');
const view = {
  page: Object.hasOwn(views.pages,saved) ? saved : 'queue',
  finished:false, expanded:'', scope:'', issues:false,
  peers:null, probing:false, peerError:''
};
let data, previous = '', closed = false;
let nextPoll, nextWorkers, pollNumber = 0, probeNumber = 0;
let appearance = sessionStorage.getItem('appearance') || '';
const dialogs = forms(()=>data, changed);
const busy = new Set();

function applyTheme() {
  const dark = appearance ? appearance === 'dark' : darkMode.matches;
  document.documentElement.style.colorScheme = dark ? 'dark' : 'light';
  theme.innerHTML = icon(dark ? 'sun':'moon',18);
  theme.title = dark ? 'Use light theme' : 'Use dark theme';
  theme.setAttribute('aria-label',theme.title);
}

function go(page, scope = '') {
  const focused = view.page;
  view.page = page;
  view.scope = scope;
  if (page === 'events') view.issues = false;
  sessionStorage.setItem('page',page);
  if (page === 'workers') probe();
  else {
    ++probeNumber;
    clearTimeout(nextWorkers);
    view.probing = false;
  }
  draw(true);
  if (page !== focused) scrollTo(0,0);
}

function draw(force = false) {
  if (!data || closed) return;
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
  let selector;
  if (active && main.contains(active)) {
    if (active.dataset.act) selector = `[data-act="${CSS.escape(active.dataset.act)}"]${active.dataset.id == null ? '' : `[data-id="${CSS.escape(active.dataset.id)}"]`}`;
    else if (active.id) selector = '#'+CSS.escape(active.id);
    else if (active.matches('summary')) selector = `details[data-version="${CSS.escape(active.parentElement.dataset.version)}"] summary`;
  }
  const left = $('.table-box',main)?.scrollLeft || 0;
  const open = [...main.querySelectorAll('details[open]')].map(d=>d.dataset.version);
  main.innerHTML = html;
  const table = $('.table-box',main);
  if (table) table.scrollLeft = left;
  for (const details of main.querySelectorAll('details')) details.open = open.includes(details.dataset.version);
  if (selector && !modal.open) $(selector,main)?.focus({preventScroll:true});
}

function changed(kind) {
  if (kind === 'added') {
    view.finished = false;
    view.expanded = '';
    if (view.page !== 'queue') go('queue');
  }
  if (kind === 'workers') probe();
  refresh();
}

async function probe() {
  clearTimeout(nextWorkers);
  if (closed || view.page !== 'workers') return;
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
  banner.textContent = error;
}

async function refresh() {
  if (closed) return;
  const version = ++pollNumber;
  clearTimeout(nextPoll);
  try {
    const current = await api('state');
    if (closed || version !== pollNumber) return;
    const first = !data;
    const completed = current.jobs.filter(job => job.status === 'finished' && data?.jobs.some(old => old.id === job.id && old.status !== 'finished'));
    data = current;
    document.title = views.tabTitle(data.jobs);
    setNames(data.names);
    if (view.scope && !data.jobs.some(j => j.id === view.scope)) view.scope = '';
    if (completed.length && !modal.open) notify('Ready to download · '+completed[0].name);
    if (!data.jobs.some(j => j.status === 'finished')) view.finished = false;
    else if (first || completed.length) {
      if (data.jobs.every(j=>j.status === 'finished')) view.finished = true;
    }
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
      closed = true;
      document.title = 'Ferris Swarm';
      connection('Locked','lost');
      main.innerHTML = `<div class="panel empty">${icon('computer',28)}<h2>Open Ferris Swarm from your applications</h2><p>Use the private launcher to connect this tab to your local dashboard.</p></div>`;
    } else {
      console.warn('Dashboard unavailable',error.message);
      document.title = 'Reconnecting · Ferris Swarm';
      connection('Reconnecting','lost','Connection lost. Showing the last update while reconnecting.');
      if (!data) main.innerHTML = '<div class="panel empty"><h2>Waiting for Ferris Swarm</h2><p>Reopen the app from your applications if the service has stopped.</p></div>';
    }
  } finally {
    if (!closed && version === pollNumber) {
      nextPoll = setTimeout(refresh, document.hidden ? 5000 : data?.jobs.some(j => inProgress(j) || j.status==='queued') ? 650 : 2700);
    }
  }
}

function reveal(id) {
  view.finished = data.jobs.find(j=>j.id===id)?.status==='finished';
  view.expanded = id;
  go('queue');
  const row = $(`[data-job="${CSS.escape(id)}"]`,main);
  row?.scrollIntoView({block:'nearest'});
  $('.title',row || main)?.focus({preventScroll:true});
}

async function command(id, action) {
  await api('jobs/'+id,'POST',{action});
  refresh();
}

async function handle(act,id) {
  const job = data.jobs.find(j => j.id === id);
  switch (act) {
    case 'nav': go(id); break;
    case 'filter': view.finished = id === 'finished'; draw(true); break;
    case 'expand': view.expanded = view.expanded === id ? '' : id; draw(true); break;
    case 'inspect': reveal(id); break;
    case 'timing': case 'events': go(act,id); break;
    case 'add': dialogs.add(); break;
    case 'choose': dialogs.choose(); break;
    case 'edit': if (job) dialogs.edit(job); break;
    case 'download': download(id); break;
    case 'start': case 'pause': await command(id,act); break;
    case 'start-all': {
      try {
        for (const ready of data.jobs.filter(j=>j.status==='ready')) await api('jobs/'+ready.id,'POST',{action:'start'});
      } finally { refresh(); }
      break;
    }
    case 'limit': await api('queue','POST',{limit:data.limit+Number(id)}); await refresh(); break;
    case 'cancel':
      dialogs.confirm('Cancel encoding?',`Stop “${job.name}” and keep its verified segments for a later retry.`,
        'Cancel job',() => command(id,'cancel'));
      break;
    case 'remove':
      dialogs.confirm('Remove this job?',`Remove “${job.name}” and its stored files${job.status === 'finished' ? ', including the finished video' : ''}? Your original video and any downloads stay on disk.`,
        'Remove job',async () => {
          await api('jobs/'+id,'DELETE');
          refresh();
          notify('Job removed.');
        });
      break;
    case 'refresh': await probe(); break;
    case 'cpu-slots': dialogs.cpuSlots(); break;
    case 'share': dialogs.share(); break;
    case 'pair': dialogs.pair(id); break;
    case 'copy': await dialogs.copy(); break;
    case 'rename': dialogs.rename(id); break;
    case 'stop-share':
      dialogs.confirm('Stop this worker?','Connected clients will lose their current attempts on this worker. Saved pairings are kept.',
        'Stop worker',async () => {
          await api('share','DELETE');
          changed('workers');
          notify('Worker stopped.');
        });
      break;
    case 'forget':
      dialogs.confirm('Forget this worker?',`Remove the saved connection to “${id}” from this computer? Running jobs may still finish. You will need a pairing code to reconnect.`,
        'Forget worker',async () => {
          await api('workers/forget','POST',{id});
          changed('workers');
          notify('Pairing removed from this computer.');
        });
      break;
    case 'quit':
      dialogs.confirm('Quit Ferris Swarm?','Pause active encodes, keep saved segments, and stop the dashboard and any worker started here. Close just the tab to leave them running.',
        'Quit Ferris Swarm',async () => {
          await api('quit','POST');
          closed = true;
          document.title = 'Stopped · Ferris Swarm';
          clearTimeout(nextPoll);
          clearTimeout(nextWorkers);
          sessionStorage.removeItem('session');
          connection('Stopped','');
          $('#tip').textContent = '';
          nav.replaceChildren();
          quit.hidden = true;
          data = null;
          main.innerHTML = '<div class="panel empty"><h2>Ferris Swarm has stopped</h2><p>You can close this tab. Reopen the app from your applications to return to the queue.</p></div>';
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
    sessionStorage.setItem('appearance',appearance);
    applyTheme();
    return;
  }
  const key = act+':'+id;
  if (!data || closed || busy.has(key)) return;
  busy.add(key);
  try { await handle(act,id); }
  catch (err) { notify(err.message); refresh(); }
  finally { busy.delete(key); }
});
main.addEventListener('change',e => {
  if (e.target.id === 'scope') view.scope = e.target.value;
  if (e.target.id === 'issues') view.issues = e.target.checked;
  draw(true);
});
document.addEventListener('visibilitychange',() => { if (!document.hidden) refresh(); });
darkMode.addEventListener('change',applyTheme);
quit.innerHTML = icon('power',17);
applyTheme();
refresh();
