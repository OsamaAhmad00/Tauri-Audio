import { invoke } from '@tauri-apps/api/core';
import { save } from '@tauri-apps/plugin-dialog';

let liveCapture: boolean = false;
let fileTargetUri: string = "";

const elementTrigger = document.getElementById("action-trigger") as HTMLButtonElement;
const elementBrowse = document.getElementById("action-browse") as HTMLButtonElement;
const elementPause = document.getElementById("action-pause") as HTMLButtonElement;
const elementDisplay = document.getElementById("target-display") as HTMLInputElement;
const elementState = document.getElementById("display-state") as HTMLSpanElement;
const elementRoot = document.getElementById("component-root") as HTMLDivElement;
const elementDevicePicker = document.getElementById("device-picker") as HTMLSelectElement;

interface AudioDevicesResponse {
  devices: string[];
  default_device: string | null;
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

elementBrowse.addEventListener("click", async () => {
  try {
    const targetSelection = await save({
      title: "Set Output Capture Target Location",
      filters: [{
        name: "Waveform Audio File",
        extensions: ["wav"]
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

    try {
      await invoke("start_recording", {
        exportPath: fileTargetUri,
        deviceName: selectedDevice
      });

      liveCapture = true;
      elementTrigger.textContent = "Stop / Export";
      elementTrigger.className = "btn-action state-active";
      elementPause.style.display = "block";
      elementPause.textContent = "Pause";
      elementPause.classList.remove("state-paused");

      elementDevicePicker.disabled = true;
      elementState.textContent = "CAPTURING AUDIO STREAM";
      elementRoot.classList.add("recording");
    } catch (err) {
      alert(`Initialization Error: ${err}`);
    }
  } else {
    try {
      await invoke("stop_recording");

      liveCapture = false;
      elementTrigger.textContent = "Start Capture";
      elementTrigger.className = "btn-action state-idle";
      elementPause.style.display = "none";

      elementDevicePicker.disabled = false;
      elementState.textContent = "FILE EXPORTED SUCCESSFULLY";
      elementRoot.classList.remove("recording", "paused");
    } catch (err) {
      alert(`Termination Error: ${err}`);
    }
  }
});

initDeviceList();