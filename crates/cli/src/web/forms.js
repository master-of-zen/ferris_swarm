import {$, api, esc, notify, icon, square, option, bytes, codecs, modes, upload, workerName, inProgress} from './ui.js';

const modal = $('#modal');
const picker = $('#picker');
const submit = (text, name = 'ok', mark = '', style = 'primary') =>
  `<button type="submit" class="btn ${style}" value="${name}">${icon(mark)}${text}</button>`;
const presets = ['Ultrafast','Superfast','Very fast','Faster','Fast','Medium','Slow','Slower','Very slow','Placebo'];
const hints = {
  only:'Video stays on this computer. No remote workers are contacted.',
  auto:'Use compatible paired workers first. Encode here if none are ready.',
  on:'Send segments to compatible paired workers and use local CPU slots.',
  off:'Send segments to compatible paired workers. This computer still scans and combines the video.'
};

export function forms(state, changed) {
  let files = [], busy = false, uploading = null, dialogType = '';
  const cancel = () => {
    if (uploading) uploading.abort();
    else if (!busy) modal.close();
  };
  modal.addEventListener('cancel', e => { e.preventDefault(); cancel(); });
  modal.addEventListener('close', () => {
    if (modal.open) return;
    modal.replaceChildren();
    files = [];
    dialogType = '';
  });
  window.addEventListener('beforeunload', e => {
    if (uploading) { e.preventDefault(); e.returnValue = true; }
  });

  function show(type, title, body, buttons, onSubmit) {
    dialogType = type;
    busy = false;
    modal.className = ['add','edit'].includes(type) ? 'large' : '';
    modal.innerHTML = `<form autocomplete="off">
      <div class="between dialog-head"><h2 id="dialog-title">${esc(title)}</h2>${square('dismiss','Close','close')}</div>
      <div class="stack dialog-body">${body}</div>
      <div id="dialog-error" role="alert" class="notice" hidden></div>
      <div class="dialog-actions">
        <button type="button" class="btn left" data-act="dismiss">${onSubmit ? 'Cancel':'Close'}</button>${buttons}
      </div></form>`;
    const form = $('form',modal);
    const error = $('#dialog-error',modal);
    const base = $('.dialog-body',modal);
    const cancelButton = $('.left',form);
    const lock = value => {
      busy = value;
      base.inert = value;
      for (const b of form.querySelectorAll('button[type=submit]')) {
        b.disabled = value;
        if (value) b.dataset.label = b.innerHTML;
        if (!value && b.dataset.label) b.innerHTML = b.dataset.label;
      }
      cancelButton.textContent = value && type === 'add' ? 'Stop upload' : 'Cancel';
      for (const b of form.querySelectorAll('[data-act="dismiss"]')) b.disabled = value && type !== 'add';
    };
    form.onsubmit = async e => {
      e.preventDefault();
      if (busy || !onSubmit) return;
      error.hidden = true;
      const values = new FormData(form);
      lock(true);
      if (e.submitter) e.submitter.textContent = type === 'add' ? 'Adding…' : 'Working…';
      try {
        await onSubmit(values, e.submitter?.value);
        modal.close();
      } catch (err) {
        error.textContent = err.message;
        error.hidden = false;
        error.scrollIntoView({block:'nearest'});
      } finally {
        lock(false);
      }
    };
    modal.showModal();
  }

  function confirm(title, text, label, action, destructive = true) {
    show('confirm',title,`<p class="wrap">${esc(text)}</p>`,
      submit(esc(label),'ok','',destructive?'danger':'primary'),action);
  }

  function fileList() {
    const total = files.reduce((n,f) => n + f.size,0);
    const rows = files.map((file,i) =>
      `<div class="file">${icon('film',18)}<span class="truncate grow" title="${esc(file.name)}">${esc(file.name)}</span>
        <span class="small dim">${bytes(file.size)}</span>${square('unpick','Remove '+file.name,'close',i)}</div>`).join('');
    $('#selection').innerHTML = rows ? `<div class="form-label"><h3>${files.length} video${files.length===1?'':'s'} · ${bytes(total)}</h3>
      <button class="link" type="button" data-act="choose">${icon('add')}Add more</button></div>
      <div class="file-items">${rows}</div>` :
      `<button type="button" class="pick-zone" data-act="choose">${icon('upload',25)}
      <strong>Drop videos or browse files</strong><span class="hint">MP4, MKV, MOV, WebM and more</span></button>`;
  }

  function settingsForm(settings) {
    const avc = settings.codec.startsWith('x');
    return `<div class="fields">
      <label class="field wide">Encode on
        <select name="mode">${Object.entries(modes).map(([id,label])=>option(id,label,settings.mode)).join('')}</select>
        <span id="privacy" class="hint"></span>
      </label>
      <div class="selected-workers stack tight wide" id="targets" hidden></div>
      <label class="field wide">Video encoder
        <select name="codec">${Object.entries(codecs).map(([id,c])=>option(id,c.name+' · '+c.description,settings.codec)).join('')}</select>
        <span class="hint" id="codec-note" hidden></span>
      </label>
      <label class="field">Quality (CRF)
        <input type="number" name="crf" required min="0" max="${avc?51:63}" step="${avc?0.1:1}" value="${settings.crf}">
        <small>Lower keeps more detail</small>
      </label>
      <label class="field">Speed preset<select name="preset"></select><small id="speed-note"></small></label>
    </div>
    <details ${settings.pixel_format || settings.options?.length ? 'open' : ''}><summary>Advanced settings</summary>
      <div class="stack">
        <label class="field">Pixel format<select name="pixel_format"></select></label>
        <label class="field">Encoder options
          <textarea name="options" rows="2" spellcheck="false" placeholder="One key=value per line">${esc(settings.options?.join('\n') || '')}</textarea>
          <small>Optional. Only supported settings for the chosen encoder are accepted.</small>
        </label>
      </div>
    </details>`;
  }

  function bindSettings(settings) {
    const form = $('form',modal);
    const {codec,preset,crf,mode,pixel_format: format} = form.elements;
    const targets = $('#targets');
    const defaults = state().local?.capabilities.encoder_versions || {};
    function selectedCodec(value,pixfmt) {
      const spec = codecs[codec.value];
      const x = codec.value.startsWith('x');
      const labels = Array.from({length:spec.max+1},(_,i) => {
        const suffix = x ? presets[i] : i===0?'Slowest':i===spec.max?'Fastest':i===spec.preset?'Default':'';
        return option(i,i+(suffix?' · '+suffix:''), value);
      });
      preset.innerHTML = labels.join('');
      crf.max = x ? 51 : 63;
      crf.step = x ? 0.1 : 1;
      $('#speed-note').textContent = x ? 'Lower is faster' : 'Higher is faster';
      const available = ['yuv420p','yuv420p10le'];
      if (codec.value !== 'svt-av1') available.push('yuv422p10le','yuv444p10le');
      format.innerHTML = option('','Same as source',pixfmt) + available.map(f=>option(f,f,pixfmt)).join('');
      updateNote();
    }
    function updateNote() {
      const note = $('#codec-note');
      note.hidden = !['only','on'].includes(mode.value) || codec.value in defaults;
      note.textContent = 'This encoder is unavailable on this computer. Choose another encoder or worker.';
      codec.setCustomValidity(note.hidden ? '' : note.textContent);
    }
    let fetched = false, loading = false;
    async function updateMode() {
      $('#privacy').textContent = hints[mode.value];
      targets.hidden = mode.value === 'only';
      mode.setCustomValidity(!targets.hidden && loading ? 'Waiting for the saved worker list.' : '');
      updateNote();
      if (targets.hidden || fetched) return;
      fetched = true;
      loading = true;
      mode.setCustomValidity('Waiting for the saved worker list.');
      targets.textContent = 'Reading saved workers…';
      const chosen = new Set(settings.workers || []);
      try {
        const saved = await api('workers/saved');
        mode.setCustomValidity('');
        const ids = [...new Set([...saved,...chosen])];
        targets.innerHTML = !ids.length ? '<p>Pair workers from the Workers tab before starting a remote-only encode.</p>' :
          '<span class="hint">Limit to selected workers, or leave unchecked to use all compatible workers.</span>' +
          ids.map(id => `<label class="check" title="${esc(id)}"><input type="checkbox" name="worker" value="${esc(id)}" ${chosen.has(id)?'checked':''}>${esc(workerName(id))}${saved.includes(id)?'':' (no longer paired)'}</label>`).join('');
      } catch (err) {
        fetched = false;
        if (!targets.hidden) mode.setCustomValidity('Worker list unavailable. Choose this computer or try again.');
        targets.textContent = err.message;
      } finally {
        loading = false;
      }
    }
    codec.onchange = () => {
      if (Number(crf.value)>51 || !Number.isInteger(Number(crf.value))) crf.value = '28';
      selectedCodec(codecs[codec.value].preset,format.value);
    };
    mode.onchange = updateMode;
    selectedCodec(settings.preset,settings.pixel_format || '');
    updateMode();
  }

  function settingsFrom(form) {
    const mode = form.get('mode');
    return {
      mode, codec:form.get('codec'), preset:Number(form.get('preset')), crf:Number(form.get('crf')),
      pixel_format:form.get('pixel_format') || null,
      options:form.get('options').split(/\r?\n/).map(o=>o.trim()).filter(Boolean),
      workers:mode === 'only' ? [] : form.getAll('worker')
    };
  }

  async function send(values, start) {
    if (!files.length) throw new Error('Choose a video first.');
    const settings = settingsFrom(values);
    if (start && settings.mode === 'off' && !$('#targets input')) {
      throw new Error('Pair a worker in Workers before starting. You can also add the videos to the queue and start them later.');
    }
    const pending = [...files];
    const failures = [];
    uploading = new AbortController();
    const report = $('#reporting');
    report.hidden = false;
    try {
      for (const [index,file] of pending.entries()) {
        if (uploading.signal.aborted) break;
        report.innerHTML = `<b class="truncate">${index+1} / ${pending.length} · ${esc(file.name)}</b>
          <div class="track warm"><span></span></div><span class="caption small dim">Uploading…</span>`;
        try {
          await upload(file,settings,start,uploading.signal, pct => {
            $('.track span',report).style.width = pct+'%';
            $('.caption',report).textContent = pct===100 ? 'Checking video…' : `Uploading · ${pct}%`;
          });
          files.splice(files.indexOf(file),1);
          fileList();
          changed('added');
        } catch (err) {
          if (err.name === 'AbortError') break;
          failures.push(file.name+' · '+err.message);
        }
      }
      if (uploading.signal.aborted) throw new Error('Upload stopped. Videos already added stay in the queue.');
      if (failures.length) throw new Error(failures.join('\n'));
      notify(start ? 'Videos submitted for encoding.' : 'Added to the queue. Select Start when ready.');
    } finally {
      uploading = null;
      report.hidden = true;
    }
  }

  function add(incoming = []) {
    if (modal.open) {
      if (!busy && dialogType === 'add') {
        files.push(...incoming);
        fileList();
      }
      return;
    }
    const data = state();
    if (!data) return;
    files = [...incoming];
    const settings = {...data.defaults, mode:'only',options:[],workers:[]};
    const versions = data.local?.capabilities.encoder_versions || {};
    if (!(settings.codec in versions) && Object.keys(versions).length) {
      settings.codec = Object.keys(versions)[0];
      settings.preset = codecs[settings.codec].preset;
      settings.crf = 28;
    }
    show('add','Add videos',
      `<div id="selection"></div><div id="reporting" hidden></div>${settingsForm(settings)}
      <p class="hint">One MKV per video. Temporary copies are removed after a successful encode.</p>`,
      submit('Add to queue','queue','','')+submit('Start encoding','run','play'),
      (form, action) => send(form,action === 'run'));
    fileList();
    bindSettings(settings);
  }

  function edit(job) {
    show('edit','Edit settings',`<h3 class="wrap">${esc(job.name)}</h3>${settingsForm(job.settings)}
      <label class="check"><input name="restart" type="checkbox">Start over and discard saved segments on the next run</label>
      <p class="hint">Changing the codec, quality or format requires a new encode. Changing workers can reuse compatible segments.</p>`,
      submit('Save settings'), async values => {
        await api('jobs/'+job.id,'POST',{action:'configure',settings:settingsFrom(values),restart:values.has('restart')});
        changed();
        notify('Settings saved. Choose Start to encode.');
      });
    bindSettings(job.settings);
  }

  function pair(endpoint) {
    show('pair','Pair worker',`<p>On the other computer, open Workers, start a worker and select Copy pairing code. Keep this code private.</p>
      <label class="field">Pairing code
        <input name="code" type="password" required autofocus autocomplete="off" spellcheck="false" placeholder="Paste the private code">
      </label>
      <label class="field">Endpoint override (optional)
        <input name="endpoint" type="url" value="${esc(endpoint)}" placeholder="https://host:8443" autocomplete="off">
        <small>Leave blank to use the address in the code.</small>
      </label>`, submit('Pair worker','ok','connect'), async f => {
        await api('workers','POST',{code:f.get('code').trim(), endpoint:f.get('endpoint').trim() || null});
        changed('workers');
        notify('Worker verified and paired.');
      });
  }

  function rename(id) {
    const names = state().names;
    const current = Object.hasOwn(names,id) ? names[id] : '';
    show('rename','Name worker',`<p class="mono wrap">${esc(id)}</p>
      <label class="field">Display name
        <input name="name" type="text" maxlength="48" autofocus value="${esc(current)}" placeholder="Editing workstation">
        <small>This name stays on this computer. Leave it blank to use the worker ID.</small>
      </label>`,submit('Save name'),async values => {
        await api('workers/name','POST',{id,name:values.get('name')});
        changed();
        notify('Worker name saved.');
      });
  }

  function cpuSlots() {
    const data = state();
    if (data.share || data.jobs.some(inProgress)) {
      show('cpu-slots','Change CPU limit','<p>Pause active encodes and stop the shared worker before changing the limit. You can resume your jobs afterward.</p>','',null);
      return;
    }
    show('cpu-slots','Set CPU limit',`<p>Local encodes and incoming worker requests share these slots. Each slot runs one segment at a time and can use several threads.</p>
      <label class="field">CPU slots on this computer
        <input type="number" name="slots" required min="1" max="128" value="${data.local.capacity.total_slots}">
      </label>
      <label class="check"><input type="checkbox" name="reset">Use the default from this computer’s configuration</label>
      <p class="hint">The queue’s concurrent job limit controls how many videos can run together. This limit controls the total number of segments.</p>`,
      submit('Save CPU limit'), async f => {
        await api('cpu-slots','POST',{slots:f.has('reset') ? null : Number(f.get('slots'))});
        changed();
        notify('CPU limit updated.');
      });
    const reset = $('[name="reset"]',modal);
    reset.onchange = () => { $('[name="slots"]',modal).disabled = reset.checked; };
  }

  function share() {
    const slots = Math.min(128,state().local?.capacity.total_slots || 1);
    show('share','Start worker',`<p>Allow authenticated clients to encode on this computer. The dashboard stays private to this machine.</p>
      <div class="fields">
        <label class="field">Shared CPU slots<input type="number" min="1" max="${slots}" required name="slots" value="${slots}"><small>Up to ${slots} from this computer’s pool</small></label>
        <label class="field">Port<input type="number" min="0" max="65535" required name="port" value="8443"><small>0 selects a free port</small></label>
      </div>
      <label class="check"><input name="lan" type="checkbox">Allow other computers to connect</label>
      <p id="network-hint"></p>`,submit('Start worker','ok','play'), async f => {
        await api('share','POST',{lan:f.has('lan'),slots:Number(f.get('slots')),port:Number(f.get('port'))});
        changed('workers');
        notify('Worker started. Copy the pairing code to connect another client.');
      });
    const lan = $('[name="lan"]',modal);
    lan.onchange = () => {
      $('#network-hint').textContent = lan.checked ?
        'The worker will listen on all IPv4 interfaces. Use a trusted network and check your firewall.' +
        (state().mdns ? ' LAN discovery will be enabled.' : ' LAN discovery is disabled.') :
        'Only clients on this computer can connect. Enable network access to share with another computer.';
    };
    lan.onchange();
  }

  async function copy() {
    const {code} = await api('share/code','POST');
    try {
      await navigator.clipboard.writeText(code);
      notify('Private pairing code copied. Paste it only on a trusted client.');
    } catch {
      show('code','Private pairing code',`<p>Clipboard access is blocked. Copy the selected code and keep it private.</p>
        <label class="field">Pairing code<input readonly type="password" autocomplete="off"></label>
        <label class="check"><input type="checkbox">Show private code</label>`,'',null);
      const field = $('input[readonly]',modal);
      field.value = code;
      field.select();
      $('input[type=checkbox]',modal).onchange = e => {
        field.type = e.target.checked ? 'text' : 'password';
        field.select();
      };
    }
  }

  picker.onchange = () => {
    if (picker.files.length) add(picker.files);
    picker.value = '';
  };
  modal.addEventListener('click', e => {
    const button = e.target.closest('button[data-act]');
    if (!button) return;
    const {act,id} = button.dataset;
    if (act === 'dismiss') cancel();
    if (busy) return;
    if (act === 'choose') picker.click();
    if (act === 'unpick') {
      files.splice(Number(id),1);
      fileList();
    }
  });
  let dragDepth = 0;
  const dragging = value => {
    $('#drop').hidden = !value || modal.open;
    $('.pick-zone',modal)?.classList.toggle('dragover',value);
  };
  window.addEventListener('dragenter', e => {
    if (e.dataTransfer.types.includes('Files')) { dragDepth++; dragging(true); }
  });
  window.addEventListener('dragover', e => {
    if (e.dataTransfer.types.includes('Files')) e.preventDefault();
  });
  window.addEventListener('dragleave', () => {
    dragDepth = Math.max(0,dragDepth-1);
    if (!dragDepth) dragging(false);
  });
  window.addEventListener('drop', e => {
    e.preventDefault();
    dragDepth = 0;
    dragging(false);
    if (e.dataTransfer.files.length) add(e.dataTransfer.files);
  });
  return {add, edit, confirm, cpuSlots, share, pair, copy, rename, choose:()=>picker.click()};
}
