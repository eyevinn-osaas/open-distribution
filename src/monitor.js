'use strict';
// Everything from the server is set with textContent: log messages can carry text from a sender.
const INTERVAL = 2000;
const $ = (id) => document.getElementById(id);
const revealed = new Set();
let token = sessionStorage.getItem('token');
let previous = null;
let timer = null;

function el(tag, text, cls) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  if (cls) node.className = cls;
  return node;
}

function showLogin(message) {
  clearTimeout(timer);
  sessionStorage.removeItem('token');
  token = null;
  $('main').hidden = true;
  $('login').hidden = false;
  $('loginError').textContent = message || '';
}

async function get(path) {
  const response = await fetch(path, {
    headers: { 'X-Control-Token': token },
    signal: AbortSignal.timeout(5000),
  });
  if (response.status === 401 || response.status === 403) {
    const error = new Error(response.status === 401 ? 'Wrong token, or the platform sign-in has expired (reload the page).' : await response.text());
    error.auth = true;
    throw error;
  }
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return response;
}

// ---- stills: one H.264 IDR picture each, decoded here ----

const decoders = {};

function codecOf(bytes) {
  for (let i = 0; i + 6 < bytes.length; i++) {
    if (bytes[i] === 0 && bytes[i + 1] === 0 && bytes[i + 2] === 1 && (bytes[i + 3] & 0x1f) === 7) {
      return 'avc1.' + [...bytes.slice(i + 4, i + 7)].map((b) => b.toString(16).padStart(2, '0')).join('');
    }
  }
  return null;
}

async function draw(name, bytes) {
  const codec = codecOf(bytes);
  if (!codec) return;
  let entry = decoders[name];
  if (!entry || entry.codec !== codec || entry.decoder.state === 'closed') {
    const canvas = $(name);
    const decoder = new VideoDecoder({
      output: (frame) => {
        canvas.getContext('2d').drawImage(frame, 0, 0, canvas.width, canvas.height);
        frame.close();
      },
      error: (e) => console.warn(name, e),
    });
    decoder.configure({ codec, optimizeForLatency: true });
    entry = decoders[name] = { codec, decoder };
  }
  entry.decoder.decode(new EncodedVideoChunk({ type: 'key', timestamp: 0, data: bytes }));
  await entry.decoder.flush();
}

async function still(name) {
  const state = $(name + 'State');
  if (!('VideoDecoder' in window)) {
    state.textContent = 'This browser cannot decode stills here (needs WebCodecs over HTTPS or localhost).';
    state.className = 'warn';
    return;
  }
  const response = await get(`monitor/thumbnail/${name}`);
  if (response.status === 204) {
    state.textContent = 'No picture yet';
    state.className = 'dim';
    return;
  }
  const age = Number(response.headers.get('x-frame-age-ms')) / 1000;
  await draw(name, new Uint8Array(await response.arrayBuffer()));
  state.textContent = age > 6 ? `Frozen, ${age.toFixed(0)} s old` : `Updated ${age.toFixed(0)} s ago`;
  state.className = age > 6 ? 'warn' : 'dim';
}

// ---- resources ----

function meter(label, value, max, text) {
  const node = el('div', undefined, 'meter');
  const head = el('div');
  head.append(el('span', label), el('span', value == null ? 'not available' : text, 'dim'));
  const track = el('div', undefined, 'track');
  const fill = el('i');
  fill.style.width = `${value == null || !max ? 0 : Math.min(100, (100 * value) / max)}%`;
  track.append(fill);
  node.append(head, track);
  return node;
}

const gib = (bytes) => (bytes / 2 ** 30).toFixed(2);

function resources(data) {
  const r = data.resources;
  const nodes = [
    meter('CPU', r.cpuCores, r.cpuLimitCores,
      r.cpuCores == null ? '' : `${r.cpuCores.toFixed(2)} of ${r.cpuLimitCores} cores`),
    meter('Memory', r.memoryBytes, r.memoryLimitBytes,
      r.memoryBytes == null ? '' : `${gib(r.memoryBytes)} GiB` + (r.memoryLimitBytes ? ` of ${gib(r.memoryLimitBytes)}` : '')),
  ];
  const g = r.gpu;
  if (g) {
    const percent = (label, v) => meter(label, v, 100, `${v} %`);
    nodes.push(
      percent('GPU', g.gpuPercent),
      percent('NVENC', g.encoderPercent),
      percent('NVDEC', g.decoderPercent),
      meter('GPU memory', g.memoryUsedMib, g.memoryTotalMib, `${g.memoryUsedMib} of ${g.memoryTotalMib} MiB`),
      el('div', `${g.name}, ${g.temperatureC} °C. GPU figures cover the whole card.`, 'dim'),
    );
  } else {
    nodes.push(el('div', data.backend === 'nvidia' ? 'GPU figures are not available.' : 'Running on CPU.', 'dim'));
  }
  $('resources').replaceChildren(...nodes);
}

// ---- alerts and log ----

function alerts(data) {
  const list = [];
  const add = (level, text) => list.push(el('li', text, level));
  if (!data.ready) add('bad', 'The program pipeline produces no output.');
  if (data.backendProblem) add('warn', `GPU not in use: ${data.backendProblem}`);
  const age = data.input.frameAgeMs;
  if (age == null || age > 3000) add('bad', 'No video on the input. Outputs show the slate.');
  for (const o of data.outputs) {
    // An output without a receiver is torn down and retried, so "running" alone says little.
    if (!o.connected) add('warn', `${o.name} has no receiver.`);
  }
  const g = data.graphics;
  if (g.state.template && !g.rendererRunning) add('warn', 'The graphics renderer is not running. Outputs show clean video.');
  if (!list.length) add('ok', 'No active alerts');
  $('alerts').replaceChildren(...list);
}

function log(entries) {
  const list = entries.slice(0, 30).map((e) => {
    const time = new Date(e.atMs).toLocaleTimeString();
    const times = e.count > 1 ? ` (${e.count} times)` : '';
    return el('li', `${time}  ${e.message}${times}`, e.level === 'error' ? 'bad' : 'warn');
  });
  $('log').replaceChildren(...(list.length ? list : [el('li', 'Nothing since start', 'dim')]));
}

// ---- addresses ----

function masked(url) {
  if (url.startsWith('rtmp')) return url.replace(/^(rtmps?:\/\/)(?:[^/@]*@)?([^/?]*).*/, '$1$2/••••');
  return url.replace(/(passphrase=)[^&]*/i, '$1••••');
}

function addressRow(key, title, status, address) {
  const row = el('div', undefined, 'row');
  const head = el('div');
  head.append(el('strong', title), el('span', `  ${status.text}`, status.cls));
  const line = el('div', undefined, 'address');
  const shown = revealed.has(key);
  const show = el('button', shown ? 'Hide' : 'Show');
  show.onclick = () => {
    if (!revealed.delete(key)) revealed.add(key);
    render(previous.data);
  };
  const copy = el('button', 'Copy');
  copy.onclick = () => navigator.clipboard.writeText(address.url);
  line.append(el('code', shown ? address.url : masked(address.url)), show, copy);
  row.append(head, line);
  return row;
}

function render(data) {
  const input = data.input.address;
  const live = data.input.frameAgeMs != null && data.input.frameAgeMs <= 3000;
  const rows = [
    addressRow('input', input.derived ? 'Input: send to' : 'Input: configured address',
      live ? { text: 'receiving', cls: 'ok' } : { text: 'no video', cls: 'bad' }, input),
  ];
  data.outputs.forEach((o, i) => {
    const before = previous && previous.before && previous.before.outputs[i];
    const seconds = previous && previous.seconds;
    const kbps = before && seconds ? Math.max(0, ((o.srtBytesSent - before.srtBytesSent) * 8) / seconds / 1000) : null;
    const rate = kbps == null ? '' : `, sending ${Math.round(kbps)} kbit/s`;
    rows.push(addressRow(o.name,
      `${o.name} ${o.size}, ${o.bitrateKbps} kbit/s: ${o.address.derived ? 'receive at' : 'configured address'}`,
      o.connected ? { text: `connected${rate}`, cls: 'ok' } : { text: 'no receiver', cls: 'warn' }, o.address));
  });
  $('addresses').replaceChildren(...rows);
}

async function refresh() {
  clearTimeout(timer);
  if (!token) return;
  try {
    const data = await (await get('monitor/data')).json();
    const now = performance.now();
    previous = { data, at: now, before: previous && previous.data, seconds: previous && (now - previous.at) / 1000 };
    $('login').hidden = true;
    $('main').hidden = false;
    $('link').textContent = '';
    $('summary').textContent =
      `${data.format} · ${data.backend} · v${data.version} · up ${Math.floor(data.uptimeSeconds / 60)} min`;
    resources(data);
    alerts(data);
    log(data.log);
    render(data);
    await Promise.all([still('input'), still('program')]);
  } catch (error) {
    if (error.auth) return showLogin(error.message);
    $('link').textContent = `No contact with the service: ${error.message}. Figures are old.`;
  }
  timer = setTimeout(refresh, INTERVAL);
}

$('login').addEventListener('submit', (event) => {
  event.preventDefault();
  token = $('token').value;
  sessionStorage.setItem('token', token);
  $('token').value = '';
  refresh();
});

if (token) refresh();
else showLogin();
