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

    try {
      await invoke("start_recording", { exportPath: fileTargetUri });

      liveCapture = true;
      elementTrigger.textContent = "Stop / Export";
      elementTrigger.className = "btn-action state-active";
      elementPause.style.display = "block"; // Make pause button visible
      elementPause.textContent = "Pause";
      elementPause.classList.remove("state-paused");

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
      elementPause.style.display = "none"; // Hide pause button on end

      elementState.textContent = "FILE EXPORTED SUCCESSFULLY";
      elementRoot.classList.remove("recording", "paused");
    } catch (err) {
      alert(`Termination Error: ${err}`);
    }
  }
});