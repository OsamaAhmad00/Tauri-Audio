use std::fs::File;
use std::io::BufWriter;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::Sample;
use hound::WavWriter;

struct AudioRecorderState {
    writer: Arc<Mutex<Option<WavWriter<BufWriter<File>>>>>,
    stream: Arc<Mutex<Option<cpal::Stream>>>,
    is_paused: Arc<AtomicBool>,
}

#[derive(serde::Serialize)]
struct AudioDevicesResponse {
    devices: Vec<String>,
    default_device: Option<String>,
}

fn get_audio_host() -> cpal::Host {
    #[cfg(target_os = "windows")]
    {
        cpal::host_from_id(cpal::HostId::Wasapi).unwrap_or_else(|_| cpal::default_host())
    }
    #[cfg(not(target_os = "windows"))]
    {
        cpal::default_host()
    }
}

#[tauri::command]
fn get_audio_devices() -> Result<AudioDevicesResponse, String> {
    let host = get_audio_host();
    let devices = host
        .input_devices()
        .map_err(|e| format!("Failed to list input devices: {}", e))?;

    let mut device_names = Vec::new();
    for device in devices {
        if let Ok(name) = device.name() {
            device_names.push(name);
        }
    }

    let default_device = host.default_input_device().and_then(|d| d.name().ok());

    Ok(AudioDevicesResponse {
        devices: device_names,
        default_device,
    })
}

#[tauri::command]
fn start_recording(
    state: tauri::State<'_, AudioRecorderState>,
    export_path: String,
    device_name: String,
) -> Result<(), String> {
    state.is_paused.store(false, Ordering::SeqCst);

    let host = get_audio_host();
    let devices = host
        .input_devices()
        .map_err(|e| format!("Failed to access input devices: {}", e))?;

    let mut chosen_device = None;
    for device in devices {
        if let Ok(name) = device.name() {
            if name == device_name {
                chosen_device = Some(device);
                break;
            }
        }
    }

    let device = match chosen_device {
        Some(d) => d,
        None => host
            .default_input_device()
            .ok_or_else(|| "Requested device not found and no default available".to_string())?,
    };

    let supported_config = device
        .default_input_config()
        .map_err(|e| format!("Failed to get device input config: {}", e))?;

    let sample_format = supported_config.sample_format();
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

    if let Ok(mut guard) = state.writer.lock() {
        *guard = Some(writer);
    }

    let writer_callback_clone = Arc::clone(&state.writer);
    let is_paused_clone = Arc::clone(&state.is_paused);

    let process_samples = move |data: &[f32]| {
        if is_paused_clone.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut guard) = writer_callback_clone.lock() {
            if let Some(ref mut wav_writer) = *guard {
                for &sample in data {
                    let s_i16 = i16::from_sample(sample);
                    let _ = wav_writer.write_sample(s_i16);
                }
            }
        }
    };

    let stream = match sample_format {
        cpal::SampleFormat::I16 => device.build_input_stream(
            &config,
            move |data: &[i16], _: &cpal::InputCallbackInfo| {
                let float_buffer: Vec<f32> = data.iter().map(|&s| s.to_float_sample()).collect();
                process_samples(&float_buffer);
            },
            move |err| { eprintln!("Stream error: {}", err); },
            None,
        ),
        cpal::SampleFormat::I32 => device.build_input_stream(
            &config,
            move |data: &[i32], _: &cpal::InputCallbackInfo| {
                let float_buffer: Vec<f32> = data.iter().map(|&s| s.to_float_sample()).collect();
                process_samples(&float_buffer);
            },
            move |err| { eprintln!("Stream error: {}", err); },
            None,
        ),
        cpal::SampleFormat::F32 => device.build_input_stream(
            &config,
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                process_samples(data);
            },
            move |err| { eprintln!("Stream error: {}", err); },
            None,
        ),
        _ => return Err("Unsupported hardware audio data layout sample format.".to_string()),
    }.map_err(|e| format!("Failed to build input stream: {}", e))?;

    stream.play().map_err(|e| format!("Failed to start audio stream: {}", e))?;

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
    if let Ok(mut s) = state.stream.lock() {
        *s = None;
    }

    if let Ok(mut w) = state.writer.lock() {
        if let Some(wav_writer) = w.take() {
            wav_writer.finalize().map_err(|e| format!("Failed to finalize WAV file: {}", e))?;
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
        .invoke_handler(tauri::generate_handler![
            get_audio_devices,
            start_recording,
            stop_recording,
            toggle_pause
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}