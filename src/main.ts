import { invoke } from '@tauri-apps/api/core';
import { save } from '@tauri-apps/plugin-dialog';

let liveCapture: boolean = false;
let fileTargetUri: string = "";
let sizePollInterval: ReturnType<typeof setInterval> | null = null;

const elementTrigger = document.getElementById("action-trigger") as HTMLButtonElement;
const elementBrowse = document.getElementById("action-browse") as HTMLButtonElement;
const elementPause = document.getElementById("action-pause") as HTMLButtonElement;
const elementDisplay = document.getElementById("target-display") as HTMLInputElement;
const elementState = document.getElementById("display-state") as HTMLSpanElement;
const elementRoot = document.getElementById("component-root") as HTMLDivElement;
const elementDevicePicker = document.getElementById("device-picker") as HTMLSelectElement;
const elementCodecToggle = document.getElementById("codec-toggle") as HTMLInputElement;
const elementCodecHint = document.getElementById("codec-hint") as HTMLSpanElement;
const elementFileSize = document.getElementById("file-size") as HTMLSpanElement;
const elementRawSize = document.getElementById("raw-size") as HTMLSpanElement;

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

async function initDeviceList() {
  try {
    const response: AudioDevicesResponse = await invoke("get_audio_devices");
    elementDevicePicker.innerHTML = "";

    if (response.devices.length === 0) {
      elementDevicePicker.innerHTML = '<option value="">No devices discovered</option>';
      return;
    }

    response.devices.forEach((deviceName) => {
      const option = document.createElement("option");
      option.value = deviceName;
      option.textContent = deviceName;

      if (response.default_device && deviceName === response.default_device) {
        option.selected = true;
      }

      elementDevicePicker.appendChild(option);
    });
  } catch (err) {
    elementDevicePicker.innerHTML = `<option value="">Failed to list inputs: ${err}</option>`;
  }
}

// ── Codec toggle ────────────────────────────────────────
elementCodecToggle.addEventListener("change", () => {
  if (elementCodecToggle.checked) {
    elementCodecHint.textContent = "Uncompressed PCM — highest quality, larger files";
  } else {
    elementCodecHint.textContent = "FLAC lossless compression — ~50–60% smaller files";
  }
});

// ── Size polling ────────────────────────────────────────
function startSizePolling() {
  if (sizePollInterval) return;
  sizePollInterval = setInterval(async () => {
    try {
      const sizes: FileSizesResponse = await invoke("get_file_sizes");
      elementFileSize.textContent = formatBytes(sizes.encoded_bytes);
      elementRawSize.textContent = formatBytes(sizes.raw_bytes);

      // When FLAC encoding finishes (after stop), show the real compressed size
      if (sizes.encoding_complete && !liveCapture) {
        elementFileSize.textContent = formatBytes(sizes.encoded_bytes);
        stopSizePolling();
      }
    } catch {
      // Silently ignore polling errors
    }
  }, 200);
}

function stopSizePolling() {
  if (sizePollInterval) {
    clearInterval(sizePollInterval);
    sizePollInterval = null;
  }
}

// ── Browse ───────────────────────────────────────────────
elementBrowse.addEventListener("click", async () => {
  try {
    const useRaw = elementCodecToggle.checked;
    const ext = useRaw ? "wav" : "flac";
    const extLabel = useRaw ? "Waveform Audio File" : "FLAC Compressed Audio";

    const targetSelection = await save({
      title: "Set Output Capture Target Location",
      filters: [{
        name: extLabel,
        extensions: [ext]
      }]
    });

    if (targetSelection) {
      fileTargetUri = targetSelection;
      elementDisplay.value = targetSelection;
    }
  } catch (error) {
    console.error("Native dialog failure:", error);
  }
});

// ── Pause ────────────────────────────────────────────────
elementPause.addEventListener("click", async () => {
  try {
    const isPausedNow: boolean = await invoke("toggle_pause");

    if (isPausedNow) {
      elementPause.textContent = "Resume";
      elementPause.classList.add("state-paused");
      elementState.textContent = "CAPTURE PAUSED";
      elementRoot.classList.remove("recording");
      elementRoot.classList.add("paused");
    } else {
      elementPause.textContent = "Pause";
      elementPause.classList.remove("state-paused");
      elementState.textContent = "CAPTURING AUDIO STREAM";
      elementRoot.classList.remove("paused");
      elementRoot.classList.add("recording");
    }
  } catch (err) {
    alert(`Pause Control Error: ${err}`);
  }
});

// ── Start / Stop ─────────────────────────────────────────
elementTrigger.addEventListener("click", async () => {
  if (!liveCapture) {
    if (!fileTargetUri) {
      alert("Please map an explicit file destination using Browse first!");
      return;
    }

    const selectedDevice = elementDevicePicker.value;
    if (!selectedDevice) {
      alert("Please select a valid audio source input device first!");
      return;
    }

    const useRaw = elementCodecToggle.checked; // checked = lossless raw WAV

    try {
      await invoke("start_recording", {
        exportPath: fileTargetUri,
        deviceName: selectedDevice,
        useCodec: !useRaw // use_codec=true means FLAC compressed
      });

      liveCapture = true;
      elementTrigger.textContent = "Stop / Export";
      elementTrigger.className = "btn-action state-active";
      elementPause.style.display = "block";
      elementPause.textContent = "Pause";
      elementPause.classList.remove("state-paused");

      elementDevicePicker.disabled = true;
      elementCodecToggle.disabled = true;
      elementState.textContent = "CAPTURING AUDIO STREAM";
      elementRoot.classList.add("recording");

      // Reset size displays
      elementFileSize.textContent = "0 B";
      elementRawSize.textContent = "0 B";
      startSizePolling();
    } catch (err) {
      alert(`Initialization Error: ${err}`);
    }
  } else {
    try {
      stopSizePolling();

      await invoke("stop_recording", {
        exportPath: fileTargetUri
      });

      liveCapture = false;
      elementTrigger.textContent = "Start Capture";
      elementTrigger.className = "btn-action state-idle";
      elementPause.style.display = "none";

      elementDevicePicker.disabled = false;
      elementCodecToggle.disabled = false;
      elementState.textContent = "FILE EXPORTED SUCCESSFULLY";
      elementRoot.classList.remove("recording", "paused");

      // Final size fetch
      try {
        const sizes: FileSizesResponse = await invoke("get_file_sizes");
        elementFileSize.textContent = formatBytes(sizes.encoded_bytes);
        elementRawSize.textContent = formatBytes(sizes.raw_bytes);
      } catch {
        // Ignore
      }

      // Keep sizes visible briefly so user can see final stats
      setTimeout(() => {
        if (!liveCapture) {
          elementFileSize.textContent = "0 B";
          elementRawSize.textContent = "0 B";
        }
      }, 5000);
    } catch (err) {
      alert(`Termination Error: ${err}`);
    }
  }
});

initDeviceList();
