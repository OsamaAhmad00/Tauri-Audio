use std::fs::File;
use std::io::BufWriter;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use hound::WavWriter;

struct AudioRecorderState {
    // A single shared writer pointer accessible by both threads
    writer: Arc<Mutex<Option<WavWriter<BufWriter<File>>>>>,
    stream: Arc<Mutex<Option<cpal::Stream>>>,
    is_paused: Arc<AtomicBool>,
}

#[tauri::command]
fn start_recording(
    state: tauri::State<'_, AudioRecorderState>,
    export_path: String,
) -> Result<(), String> {
    // Reset states safely
    state.is_paused.store(false, Ordering::SeqCst);

    let host = cpal::default_host();

    // NOTE: On Windows, default_input_device() is typically your Microphone.
    // If you want to record desktop audio (loopback), you need a loopback host/device.
    let device = host
        .default_input_device()
        .ok_or_else(|| "No default input device available".to_string())?;

    let supported_config = device
        .default_input_config()
        .map_err(|e| format!("Failed to get default input config: {}", e))?;

    let config = supported_config.config();
    let sample_rate_val = config.sample_rate.0;

    let file = File::create(&export_path)
        .map_err(|e| format!("Failed to create file: {}", e))?;
    let buf_writer = BufWriter::new(file);

    let spec = hound::WavSpec {
        channels: config.channels,
        sample_rate: sample_rate_val,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };

    let writer = WavWriter::new(buf_writer, spec)
        .map_err(|e| format!("Failed to initialize WAV writer: {}", e))?;

    // Store the writer globally FIRST before starting the thread
    if let Ok(mut guard) = state.writer.lock() {
        *guard = Some(writer);
    }

    // Clone pointers for the asynchronous background thread
    let writer_callback_clone = Arc::clone(&state.writer);
    let is_paused_clone = Arc::clone(&state.is_paused);

    let stream = device
        .build_input_stream(
            &config,
            move |data: &[i16], _: &cpal::InputCallbackInfo| {
                if is_paused_clone.load(Ordering::Relaxed) {
                    return;
                }
                // Lock and write directly to the global writer instance
                if let Ok(mut guard) = writer_callback_clone.lock() {
                    if let Some(ref mut wav_writer) = *guard {
                        for &sample in data {
                            let _ = wav_writer.write_sample(sample);
                        }
                    }
                }
            },
            move |err: cpal::StreamError| {
                eprintln!("An error occurred on the audio stream: {}", err);
            },
            None,
        )
        .map_err(|e| format!("Failed to build input stream: {}", e))?;

    stream.play().map_err(|e| format!("Failed to start audio stream: {}", e))?;

    // Retain the stream instance so it isn't dropped out of memory
    if let Ok(mut s) = state.stream.lock() {
        *s = Some(stream);
    }

    Ok(())
}

#[tauri::command]
fn toggle_pause(state: tauri::State<'_, AudioRecorderState>) -> Result<bool, String> {
    let current = state.is_paused.load(Ordering::SeqCst);
    let new_state = !current;
    state.is_paused.store(new_state, Ordering::SeqCst);
    Ok(new_state)
}

#[tauri::command]
fn stop_recording(state: tauri::State<'_, AudioRecorderState>) -> Result<(), String> {
    // 1. Drop the stream first to completely halt the background thread callback loop
    if let Ok(mut s) = state.stream.lock() {
        *s = None;
    }

    // 2. Take ownership of the writer and call finalize() to flush headers onto disk
    if let Ok(mut w) = state.writer.lock() {
        if let Some(wav_writer) = w.take() {
            wav_writer.finalize().map_err(|e| format!("Failed to finalize WAV file: {}", e))?;
            println!("WAV file finalized successfully!");
        } else {
            return Err("No active writer found to finalize.".to_string());
        }
    }

    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(AudioRecorderState {
            writer: Arc::new(Mutex::new(None)),
            stream: Arc::new(Mutex::new(None)),
            is_paused: Arc::new(AtomicBool::new(false)),
        })
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![start_recording, stop_recording, toggle_pause])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}