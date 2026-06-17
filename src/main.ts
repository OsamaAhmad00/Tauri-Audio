import { invoke } from '@tauri-apps/api/core';
import { save, open } from '@tauri-apps/plugin-dialog';

// ── Tabs ──────────────────────────────────────────────────

document.querySelectorAll('.tab-btn').forEach(btn => {
  btn.addEventListener('click', () => {
    document.querySelectorAll('.tab-btn').forEach(b => b.classList.remove('active'));
    document.querySelectorAll('.tab-panel').forEach(p => p.classList.remove('active'));
    btn.classList.add('active');
    document.getElementById(`tab-${(btn as HTMLElement).dataset.tab}`)!.classList.add('active');
  });
});

// ── Recorder ──────────────────────────────────────────────

let liveCapture: boolean = false;
let fileTargetUri: string = "";
let sizePollInterval: ReturnType<typeof setInterval> | null = null;

const elTrigger = document.getElementById("action-trigger") as HTMLButtonElement;
const elBrowse = document.getElementById("action-browse") as HTMLButtonElement;
const elPause = document.getElementById("action-pause") as HTMLButtonElement;
const elDisplay = document.getElementById("target-display") as HTMLInputElement;
const elState = document.getElementById("display-state") as HTMLSpanElement;
const elRoot = document.getElementById("component-root") as HTMLDivElement;
const elDevPick = document.getElementById("device-picker") as HTMLSelectElement;
const elCodecPick = document.getElementById("codec-picker") as HTMLSelectElement;
const elFileSize = document.getElementById("file-size") as HTMLSpanElement;
const elRawSize = document.getElementById("raw-size") as HTMLSpanElement;

interface AudioDevicesResponse {
  devices: string[];
  default_device: string | null;
}

interface FileSizesResponse {
  encoded_bytes: number;
  raw_bytes: number;
  encoding_complete: boolean;
}

function formatBytes(bytes: number): string {
  if (bytes === 0) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  const i = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1);
  const val = bytes / Math.pow(1024, i);
  return `${val.toFixed(i === 0 ? 0 : 1)} ${units[i]}`;
}

function codecExt(c: string): { ext: string; label: string } {
  switch (c) {
    case "wav":  return { ext: "wav", label: "Waveform Audio File" };
    case "opus": return { ext: "opus", label: "Opus Compressed Audio" };
    default:     return { ext: "flac", label: "FLAC Compressed Audio" };
  }
}

async function initDeviceList() {
  try {
    const r: AudioDevicesResponse = await invoke("get_audio_devices");
    elDevPick.innerHTML = "";
    if (r.devices.length === 0) {
      elDevPick.innerHTML = '<option value="">No devices discovered</option>';
      return;
    }
    r.devices.forEach(name => {
      const o = document.createElement("option");
      o.value = name; o.textContent = name;
      if (r.default_device && name === r.default_device) o.selected = true;
      elDevPick.appendChild(o);
    });
  } catch (err) {
    elDevPick.innerHTML = `<option value="">Failed to list inputs: ${err}</option>`;
  }
}

function startSizePolling() {
  if (sizePollInterval) return;
  sizePollInterval = setInterval(async () => {
    try {
      const s: FileSizesResponse = await invoke("get_file_sizes");
      elFileSize.textContent = formatBytes(s.encoded_bytes);
      elRawSize.textContent = formatBytes(s.raw_bytes);
      if (s.encoding_complete && !liveCapture) stopSizePolling();
    } catch { /* ignore */ }
  }, 200);
}

function stopSizePolling() {
  if (sizePollInterval) { clearInterval(sizePollInterval); sizePollInterval = null; }
}

elBrowse.addEventListener("click", async () => {
  const c = elCodecPick.value;
  const { ext, label } = codecExt(c);
  const sel = await save({ title: "Set Output Location", filters: [{ name: label, extensions: [ext] }] });
  if (sel) { fileTargetUri = sel; elDisplay.value = sel; }
});

elPause.addEventListener("click", async () => {
  try {
    const paused: boolean = await invoke("toggle_pause");
    if (paused) {
      elPause.textContent = "Resume"; elPause.classList.add("state-paused");
      elState.textContent = "CAPTURE PAUSED";
      elRoot.classList.remove("recording"); elRoot.classList.add("paused");
    } else {
      elPause.textContent = "Pause"; elPause.classList.remove("state-paused");
      elState.textContent = "CAPTURING AUDIO STREAM";
      elRoot.classList.remove("paused"); elRoot.classList.add("recording");
    }
  } catch (err) { alert(`Pause: ${err}`); }
});

elTrigger.addEventListener("click", async () => {
  if (!liveCapture) {
    if (!fileTargetUri) { alert("Browse to select a destination file first!"); return; }
    const dev = elDevPick.value;
    if (!dev) { alert("Select an audio input device first!"); return; }
    const codec = elCodecPick.value;
    try {
      await invoke("start_recording", { exportPath: fileTargetUri, deviceName: dev, codecName: codec });
      liveCapture = true;
      elTrigger.textContent = "Stop / Export"; elTrigger.className = "btn-action state-active";
      elPause.style.display = "block"; elPause.textContent = "Pause"; elPause.classList.remove("state-paused");
      elDevPick.disabled = true; elCodecPick.disabled = true;
      elState.textContent = "CAPTURING AUDIO STREAM"; elRoot.classList.add("recording");
      elFileSize.textContent = "0 B"; elRawSize.textContent = "0 B";
      startSizePolling();
    } catch (err) { alert(`Start: ${err}`); }
  } else {
    try {
      stopSizePolling();
      await invoke("stop_recording", { exportPath: fileTargetUri });
      liveCapture = false;
      elTrigger.textContent = "Start Capture"; elTrigger.className = "btn-action state-idle";
      elPause.style.display = "none";
      elDevPick.disabled = false; elCodecPick.disabled = false;
      elState.textContent = "FILE EXPORTED SUCCESSFULLY";
      elRoot.classList.remove("recording", "paused");
      try {
        const s: FileSizesResponse = await invoke("get_file_sizes");
        elFileSize.textContent = formatBytes(s.encoded_bytes);
        elRawSize.textContent = formatBytes(s.raw_bytes);
      } catch { /* ignore */ }
      setTimeout(() => { if (!liveCapture) { elFileSize.textContent = "0 B"; elRawSize.textContent = "0 B"; } }, 5000);
    } catch (err) { alert(`Stop: ${err}`); }
  }
});

// ── Converter ─────────────────────────────────────────────

interface ConvEntry {
  path: string;
  name: string;
  inputSize: string;
  outputSize: string;
  status: '' | 'done' | 'err';
}

interface ConvertResult {
  input_bytes: number;
  output_bytes: number;
}

const convFiles: ConvEntry[] = [];
const elConvList = document.getElementById("conv-file-list") as HTMLDivElement;
const elConvStart = document.getElementById("conv-start") as HTMLButtonElement;
const elConvCodec = document.getElementById("conv-codec-picker") as HTMLSelectElement;

function renderConvList() {
  if (convFiles.length === 0) {
    elConvList.innerHTML = '<div style="padding:1rem;color:var(--text-muted);text-align:center;font-size:0.8rem">No files added</div>';
    return;
  }
  elConvList.innerHTML = convFiles.map((f, i) => `
    <div class="file-entry">
      <span class="name" title="${f.path}">${f.name}</span>
      <span class="size-info">${f.inputSize} → ${f.outputSize || '—'}</span>
      <span class="status${f.status ? ' ' + f.status : ''}">${f.status || 'queued'}</span>
      <button data-idx="${i}">✕</button>
    </div>
  `).join('');
  elConvList.querySelectorAll('button').forEach(btn => {
    btn.addEventListener('click', () => {
      convFiles.splice(parseInt(btn.dataset.idx!), 1);
      renderConvList();
    });
  });
}

document.getElementById("conv-add-files")!.addEventListener("click", async () => {
  const sel = await open({
    title: "Select WAV Files",
    multiple: true,
    filters: [{ name: "WAV Audio", extensions: ["wav"] }],
  });
  if (!sel) return;
  const paths = Array.isArray(sel) ? sel : [sel];
  for (const p of paths) {
    if (!p) continue;
    const name = (p as string).split(/[\\/]/).pop() || p;
    // Get input file size via Tauri fs metadata
    let inputSize = "?";
    try {
      const meta: any = await invoke("get_file_meta", { path: p });
      inputSize = formatBytes(meta.size);
    } catch { /* ignore */ }
    convFiles.push({ path: p as string, name: name as string, inputSize, outputSize: '', status: '' });
  }
  renderConvList();
});

elConvStart.addEventListener("click", async () => {
  const pending = convFiles.filter(f => f.status !== 'done');
  if (pending.length === 0) { alert("Add WAV files first!"); return; }
  const codec = elConvCodec.value;
  elConvStart.textContent = "Converting...";
  elConvStart.disabled = true;

  // Run all conversions concurrently via Promise.all
  const tasks = pending.map(async (f, _idx) => {
    const outExt = codec === 'opus' ? 'opus' : 'flac';
    const outPath = f.path.replace(/\.wav$/i, `.${outExt}`);
    try {
      const r: ConvertResult = await invoke("convert_file", {
        inputPath: f.path,
        outputPath: outPath,
        codecName: codec,
      });
      f.status = 'done';
      f.outputSize = formatBytes(r.output_bytes);
    } catch (e) {
      f.status = 'err';
      console.error(`Convert ${f.name}: ${e}`);
    }
    renderConvList();
  });

  await Promise.all(tasks);
  elConvStart.textContent = "Convert All";
  elConvStart.disabled = false;
});

// ── Init ──────────────────────────────────────────────────

initDeviceList();
renderConvList();
