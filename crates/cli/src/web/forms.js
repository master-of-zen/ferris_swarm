import {$, api, esc, notify, icon, square, option, bytes, codecs, modes, upload, workerName, inProgress, presetLabel, filename, trackWarning} from './ui.js';

const modal = $('#modal');
const picker = $('#picker');
const submit = (text, name = 'ok', mark = '', style = 'primary') =>
  `<button type="submit" class="btn ${style}" value="${name}">${icon(mark)}${text}</button>`;
const hints = {
  only:'Video stays on this computer. No remote workers are contacted.',
  auto:'Use compatible paired workers first. Encode here if none are ready.',
  on:'Send segments to compatible paired workers and use local CPU slots.',
  off:'Send segments to compatible paired workers. This computer still scans and combines the video.'
};

export function forms(state, changed) {
  let files = [], busy = false, uploading = null, dialogType = '', offline = false;
  function updateSubmit() {
    const disabled = busy || offline || (dialogType === 'add' && !files.length);
    for (const button of modal.querySelectorAll('[type=submit]')) button.disabled = disabled;
  }
  function setOffline(value) {
    const reconnecting = offline && !value;
    offline = value;
    if (!modal.open) return;
    $('#dialog-offline',modal).hidden = !offline;
    updateSubmit();
    if (reconnecting) $('[name=mode]',modal)?.onchange();
  }
  const dismissIdle = () => { if (!busy && modal.open) modal.close(); };
  const cancel = () => {
    if (uploading) uploading.abort();
    else dismissIdle();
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
      ${type === 'add' ? '<div id="reporting" role="status" hidden></div>' : ''}
      <div id="dialog-error" role="alert" class="notice" tabindex="-1" hidden></div>
      <div id="dialog-offline" role="alert" class="notice" hidden>Connection lost. Retrying automatically. If the app stopped, reopen Ferris Swarm. <button type="button" class="link" data-act="retry">Retry now</button></div>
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
      base.hidden = value && type === 'add';
      updateSubmit();
      for (const b of form.querySelectorAll('button[type=submit]')) {
        b.hidden = value && type === 'add';
        if (value) b.dataset.label = b.innerHTML;
        if (!value && b.dataset.label) b.innerHTML = b.dataset.label;
      }
      cancelButton.textContent = value && type === 'add' ? 'Stop upload' : 'Cancel';
      if (value && type === 'add') cancelButton.focus({preventScroll:true});
      for (const b of form.querySelectorAll('[data-act="dismiss"]')) b.disabled = value && type !== 'add';
    };
    form.onsubmit = async e => {
      e.preventDefault();
      if (busy || offline || !onSubmit) return;
      error.hidden = true;
      const values = new FormData(form);
      let focus = error;
      lock(true);
      if (e.submitter) e.submitter.textContent = type === 'add' ? 'Adding…' : 'Working…';
      try {
        await onSubmit(values, e.submitter?.value);
        modal.close();
      } catch (err) {
        if (err.status === 409) changed();
        error.textContent = err.message;
        error.hidden = false;
        const options = form.elements.namedItem('options');
        if (err.status === 422 && options?.value.trim()) {
          options.closest('details').open = true;
          focus = options;
        }
      } finally {
        lock(false);
        if (!error.hidden) focus.focus();
      }
    };
    modal.showModal();
    setOffline(offline);
  }

  function confirm(title, text, label, action, destructive = true) {
    show('confirm',title,`<p class="wrap">${esc(text)}</p>`,
      submit(esc(label),'ok','',destructive?'danger':'primary'),action);
  }

  function fileList() {
    $('#dialog-error').hidden = true;
    updateSubmit();
    const total = files.reduce((n,f) => n + f.size,0);
    const rows = files.map((file,i) =>
      `<div class="file">${icon('film',18)}${filename(file.name)}
        <span class="small dim">${bytes(file.size)}</span>${square('unpick','Remove '+file.name,'close',i)}</div>`).join('');
    $('#selection').innerHTML = rows ? `<div class="form-label"><h3>${files.length} video${files.length===1?'':'s'} · ${bytes(total)}</h3>
      <button class="link" type="button" data-act="choose">${icon('add')}Add more</button></div>
      <div class="file-items">${rows}</div>` :
      `<button type="button" class="pick-zone" data-act="choose">${icon('upload',25)}
      <strong>Drop videos or browse files</strong><span class="hint">MP4, MKV, MOV, WebM and more</span></button>`;
  }

  function settingsForm(settings, review = false) {
    const avc = settings.codec.startsWith('x');
    const format = '<label class="field">Pixel format<select name="pixel_format"></select><small id="format-note" hidden></small></label>';
    return `${review ? format : ''}<div class="fields">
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
        <small id="quality-note"></small>
      </label>
      <label class="field">Speed preset<select name="preset"></select><small id="speed-note"></small></label>
    </div>
    <details ${(!review && settings.pixel_format) || settings.options?.length ? 'open' : ''}><summary>Advanced settings</summary>
      <div class="stack">
        ${review ? '' : format}
        <label class="field">Encoder options
          <textarea name="options" rows="2" spellcheck="false" placeholder="One key=value per line">${esc(settings.options?.join('\n') || '')}</textarea>
          <small id="options-note"></small>
        </label>
      </div>
    </details>`;
  }

  function bindSettings(settings, video = null) {
    const form = $('form',modal);
    const {codec,preset,crf,mode,pixel_format: format} = form.elements;
    const options = form.elements.namedItem('options');
    const targets = $('#targets');
    const defaults = state().local?.capabilities.encoder_versions || {};
    const drafts = new Map();
    let previousCodec = codec.value;
    function selectedCodec(value,pixfmt) {
      const spec = codecs[codec.value];
      const x = codec.value.startsWith('x');
      const labels = Array.from({length:spec.max+1},(_,i) => option(i,presetLabel(codec.value,i),value));
      preset.innerHTML = labels.join('');
      crf.max = x ? 51 : 63;
      crf.step = x ? 0.1 : 1;
      $('#quality-note').textContent = (x ? '0–51, tenths allowed.' : '0–63, whole numbers.')+' Lower keeps more detail.';
      $('#speed-note').textContent = x ? 'Lower is faster' : 'Higher is faster';
      const example = x ? 'keyint=48' : codec.value === 'svt-av1' ? 'film-grain=8' : 'tune=ssim';
      $('#options-note').textContent = `Optional. Enter one setting per line, such as ${example} for ${spec.name}.`;
      let available = ['yuv420p','yuv420p10le'];
      if (codec.value !== 'svt-av1') available.push('yuv422p10le','yuv444p10le');
      // Match the chroma alignment checks in EncodeSpec::validate_dimensions.
      if (x && video?.width % 2) available = ['yuv444p10le'];
      else if (x && video?.height % 2) available = ['yuv422p10le','yuv444p10le'];
      const same = !video || available.includes(video.format);
      const descriptions = {yuv420p:'8-bit 4:2:0',yuv420p10le:'10-bit 4:2:0',yuv422p10le:'10-bit 4:2:2',yuv444p10le:'10-bit 4:4:4'};
      format.innerHTML = option('',same ? 'Same as source' : 'Choose a format',pixfmt) +
        available.map(f=>option(f,f+' · '+descriptions[f],pixfmt)).join('');
      format.required = !same;
      const advanced = format.closest('details');
      if (advanced && !same) advanced.open = true;
      const hint = $('#format-note');
      hint.hidden = same;
      hint.textContent = available.length === 1 ? '4:4:4 keeps the original width and height with this encoder.'
        : available.includes('yuv444p10le') ? '4:4:4 keeps fine color detail in text and screen recordings.'
        : 'Choose 8-bit for broad playback support or 10-bit for more color precision.';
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
          ids.map(id => `<label class="check" title="${esc(id)}"><input type="checkbox" name="worker" value="${esc(id)}" data-paired="${saved.includes(id)}" ${chosen.has(id)?'checked':''}>${esc(workerName(id))}${saved.includes(id)?'':' (no longer paired)'}</label>`).join('');
      } catch (err) {
        fetched = false;
        if (!targets.hidden) mode.setCustomValidity('Worker list unavailable. Choose this computer or try again.');
        targets.innerHTML = `<p class="wrap">Could not load saved workers. ${esc(err.message)}</p><button type="button" class="link">Retry worker list</button>`;
        $('button',targets).onclick = updateMode;
      } finally {
        loading = false;
      }
    }
    codec.onchange = () => {
      drafts.set(previousCodec,{crf:crf.value, preset:Number(preset.value), format:format.value, options:options.value});
      const draft = drafts.get(codec.value);
      const value = Number(crf.value);
      const compatible = codec.value.startsWith('x') ? value <= 51 : Number.isInteger(value);
      crf.value = draft?.crf ?? (compatible ? crf.value : '28');
      options.value = draft?.options ?? '';
      selectedCodec(draft?.preset ?? codecs[codec.value].preset,draft?.format ?? format.value);
      previousCodec = codec.value;
    };
    mode.onchange = updateMode;
    selectedCodec(settings.preset,settings.pixel_format || '');
    updateMode();
  }

  function settingsFrom(form, start) {
    const mode = form.get('mode');
    const workers = mode === 'only' ? [] : form.getAll('worker');
    if (start && mode === 'off') {
      const available = [...modal.querySelectorAll('[data-paired=true]')];
      if (!available.length) throw new Error('Pair a worker in Workers before starting. You can also save the job and start it later.');
      if (workers.length && !available.some(box=>box.checked)) {
        throw new Error('The selected workers are no longer paired. Choose an available worker.');
      }
    }
    return {
      mode, codec:form.get('codec'), preset:Number(form.get('preset')), crf:Number(form.get('crf')),
      pixel_format:form.get('pixel_format') || null,
      options:form.get('options').split(/\r?\n/).map(o=>o.trim()).filter(Boolean),
      workers
    };
  }

  async function send(values, start) {
    if (!files.length) throw new Error('Choose a video first.');
    const settings = settingsFrom(values,start);
    let review = 0;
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
          const job = await upload(file,settings,start,uploading.signal, pct => {
            $('.track span',report).style.width = pct+'%';
            $('.caption',report).textContent = pct===100 ? 'Checking video…' : `Uploading · ${pct}%`;
          });
          if (job.status === 'needs_settings') review++;
          files.splice(files.indexOf(file),1);
          fileList();
          changed('added');
        } catch (err) {
          if (err.name === 'AbortError') break;
          // Settings are shared across the batch. Correct them once before
          // retrying instead of repeating the same failure for every file.
          if (err.status === 422) throw err;
          failures.push(file.name+' · '+err.message);
        }
      }
      const added = pending.length - files.length;
      if (uploading.signal.aborted) {
        changed();
        throw new Error('Upload stopped. '+(added ? `${added} already added to the queue. ` : '')+'You can retry the remaining files.');
      }
      if (failures.length) {
        const summary = added ? `${added} of ${pending.length} added. Only unsuccessful files are still selected.\n` : '';
        throw new Error(summary + failures.join('\n'));
      }
      if (review) notify(review === 1 ? 'One video needs settings. Your upload is saved.' : review+' videos need settings. Your uploads are saved.');
      else notify(start ? (added === 1 ? 'Video submitted for encoding.' : 'Videos submitted for encoding.') : 'Added to the queue.');
    } finally {
      uploading = null;
      report.hidden = true;
    }
  }

  function add(incoming = [], template = null) {
    if (modal.open) {
      if (!busy && dialogType === 'add') {
        files.push(...incoming);
        fileList();
      }
      return;
    }
    const data = state();
    if (!data || offline) return;
    files = [...incoming];
    // A new video never inherits consent to send segments to another computer.
    const settings = {options:[],...(template?.settings || data.defaults),mode:'only',workers:[]};
    const versions = data.local?.capabilities.encoder_versions || {};
    if (!template && !(settings.codec in versions) && Object.keys(versions).length) {
      settings.codec = Object.keys(versions)[0];
      settings.preset = codecs[settings.codec].preset;
      settings.crf = 28;
    }
    const copied = template ? `<div class="notice review wrap">Using encoder settings from “${esc(template.label)}”. Choose new videos below. Worker selection starts with this computer only.</div>` : '';
    show('add','Add videos',
      `${copied}<div id="selection"></div>${settingsForm(settings)}
      <p class="hint">One MKV per file. Only the first video track is encoded. Temporary copies are removed after a successful encode.</p>`,
      submit('Add to queue','queue','','')+submit('Start encoding','run','play'),
      (form, action) => send(form,action === 'run'));
    fileList();
    bindSettings(settings);
  }

  function edit(job) {
    const review = job.status === 'needs_settings';
    const restart = job.started ? `<label class="check"><input name="restart" type="checkbox">Start over and discard saved segments on the next run</label>
      <p class="hint">Changing the codec, quality or format requires a new encode. Changing workers can reuse compatible segments.</p>` : '';
    show('edit',review ? 'Fix settings' : 'Edit settings',`<div><h3 class="wrap">${esc(job.label)}</h3>
      <p>${job.video.width}×${job.video.height} · ${esc(job.video.codec)} · ${esc(job.video.format)}</p></div>
      ${job.video.track_count > 1 ? `<div class="notice review">${trackWarning(job.video)}</div>` : ''}
      ${review ? `<div class="notice review">${esc(job.error)} Your upload is saved.</div>` : ''}
      ${settingsForm(job.settings,review)}${restart}`,
      submit('Save settings','save','','')+submit('Save and start','run','play'), async (values,action) => {
        const start = action === 'run';
        await api('jobs/'+job.id,'POST',{
          action:'configure',settings:settingsFrom(values,start),restart:values.has('restart'),start
        },{revision:job.revision});
        await changed();
        notify(start ? 'Settings saved and video queued.' : 'Settings saved.');
      });
    bindSettings(job.settings,job.video);
  }

  function pair(endpoint) {
    show('pair','Pair worker',`<p>On the other computer, open Workers and choose Start worker. Select <strong>Allow other computers to connect</strong>, then start the worker and copy its private pairing code.</p>
      <label class="field">Pairing code
        <input name="code" type="password" required autofocus autocomplete="off" spellcheck="false" placeholder="Paste the private code">
      </label>
      <label class="field">Endpoint override (optional)
        <input name="endpoint" type="url" value="${esc(endpoint)}" placeholder="https://host:8443" autocomplete="off">
        <small>Leave blank to use the address in the code.</small>
      </label>`, submit('Pair worker','ok','connect'), async f => {
        await api('workers','POST',{code:f.get('code').trim(), endpoint:f.get('endpoint').trim() || null});
        await changed('workers');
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
        await changed();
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
        await changed();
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
        await changed('workers');
        notify(f.has('lan') ? 'Worker started. Copy the pairing code to connect another computer.' : 'Worker started for this computer only.');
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
      show('code','Private pairing code',`<p>Clipboard access is blocked. Select <strong>Show private code</strong>, then copy the highlighted text. Only share it with a trusted client.</p>
        <label class="field">Pairing code<input readonly type="password" autocomplete="off"></label>
        <label class="check"><input type="checkbox">Show private code</label>`,'',null);
      const field = $('input[readonly]',modal);
      field.value = code;
      const reveal = $('input[type=checkbox]',modal);
      reveal.focus();
      reveal.onchange = e => {
        field.type = e.target.checked ? 'text' : 'password';
        if (e.target.checked) field.select();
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
    if (act === 'retry') changed();
    if (act === 'dismiss') cancel();
    if (busy) return;
    if (act === 'choose') picker.click();
    if (act === 'unpick') {
      files.splice(Number(id),1);
      fileList();
      $(`[data-act=unpick][data-id="${Math.min(Number(id),files.length-1)}"]`,modal)?.focus();
      if (!files.length) $('.pick-zone',modal).focus();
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
  return {add, edit, confirm, cpuSlots, share, pair, copy, rename, setOffline, dismissIdle, choose:()=>picker.click()};
}
