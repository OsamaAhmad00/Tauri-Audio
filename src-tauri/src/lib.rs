use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::Sample;
use flacenc::component::BitRepr;
use flacenc::error::Verify;
use hound::WavWriter;

struct AudioRecorderState {
    writer: Arc<Mutex<Option<WavWriter<BufWriter<File>>>>>,
    stream: Arc<Mutex<Option<cpal::Stream>>>,
    is_paused: Arc<AtomicBool>,
    /// Actual bytes written to the output file
    encoded_bytes: Arc<AtomicU64>,
    /// Total raw PCM sample bytes received (samples × 2 for i16)
    raw_bytes: Arc<AtomicU64>,
    /// Accumulated i16 samples for FLAC encoding
    sample_buffer: Arc<Mutex<Vec<i16>>>,
    /// Whether we are using a codec (true = FLAC compressed, false = raw WAV)
    use_codec: Arc<AtomicBool>,
    /// Cached audio config for FLAC encoding
    audio_config: Arc<Mutex<Option<AudioConfig>>>,
    /// Export path for the FLAC background encoder thread
    flac_export_path: Arc<Mutex<Option<String>>>,
    /// Stop flag for the FLAC background encoder thread
    flac_stop_flag: Arc<AtomicBool>,
    /// Handle for the FLAC background encoder thread
    flac_thread: Arc<Mutex<Option<JoinHandle<()>>>>,
}

#[derive(Clone, Copy)]
struct AudioConfig {
    channels: u16,
    sample_rate: u32,
}

#[derive(serde::Serialize)]
struct AudioDevicesResponse {
    devices: Vec<String>,
    default_device: Option<String>,
}

#[derive(serde::Serialize)]
struct FileSizesResponse {
    encoded_bytes: u64,
    raw_bytes: u64,
    encoding_complete: bool,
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

/// Encode a buffer of i16 interleaved samples to a FLAC Vec<u8>.
fn encode_flac_to_vec(
    buffer: &[i16],
    audio_config: &Arc<Mutex<Option<AudioConfig>>>,
) -> Result<Vec<u8>, String> {
    let ac = audio_config.lock().map_err(|e| e.to_string())?;
    let config = ac.ok_or("Audio config not available".to_string())?;

    let samples_i32: Vec<i32> = buffer.iter().map(|&s| s as i32).collect();

    let flac_config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|e| format!("FLAC config error: {:?}", e))?;

    let source = flacenc::source::MemSource::from_samples(
        &samples_i32,
        config.channels as usize,
        16,
        config.sample_rate as usize,
    );

    let flac_stream = flacenc::encode_with_fixed_block_size(
        &flac_config,
        source,
        4096,
    ).map_err(|e| format!("FLAC encoding failed: {}", e))?;

    let mut sink = flacenc::bitsink::ByteSink::new();
    flac_stream.write(&mut sink).ok();

    Ok(sink.as_slice().to_vec())
}

#[tauri::command]
fn start_recording(
    state: tauri::State<'_, AudioRecorderState>,
    export_path: String,
    device_name: String,
    use_codec: bool,
) -> Result<(), String> {
    // Stop any lingering FLAC encoder thread from a previous recording
    state.flac_stop_flag.store(true, Ordering::SeqCst);
    if let Ok(mut h) = state.flac_thread.lock() {
        if let Some(handle) = h.take() {
            let _ = handle.join();
        }
    }
    state.flac_stop_flag.store(false, Ordering::SeqCst);

    state.is_paused.store(false, Ordering::SeqCst);
    state.encoded_bytes.store(0, Ordering::SeqCst);
    state.raw_bytes.store(0, Ordering::SeqCst);
    state.use_codec.store(use_codec, Ordering::SeqCst);
    state.sample_buffer.lock().map_err(|e| e.to_string())?.clear();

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

    // Cache audio config for FLAC encoding
    {
        let mut ac = state.audio_config.lock().map_err(|e| e.to_string())?;
        *ac = Some(AudioConfig {
            channels: config.channels,
            sample_rate: sample_rate_val,
        });
    }

    if use_codec {
        // ── FLAC mode: spawn background encoder thread ──────────────────
        {
            let mut path_guard = state.flac_export_path.lock().map_err(|e| e.to_string())?;
            *path_guard = Some(export_path.clone());
        }

        let sample_buffer = Arc::clone(&state.sample_buffer);
        let encoded_bytes = Arc::clone(&state.encoded_bytes);
        let audio_config = Arc::clone(&state.audio_config);
        let flac_export_path = Arc::clone(&state.flac_export_path);
        let stop_flag = Arc::clone(&state.flac_stop_flag);
        let is_paused = Arc::clone(&state.is_paused);

        let handle = thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_millis(500));

                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }

                if is_paused.load(Ordering::Relaxed) {
                    continue;
                }

                // Snapshot the buffer
                let buffer_snapshot = match sample_buffer.lock() {
                    Ok(buf) => {
                        if buf.is_empty() {
                            continue;
                        }
                        buf.clone()
                    }
                    Err(_) => continue,
                };

                // Encode to FLAC
                let compressed = match encode_flac_to_vec(&buffer_snapshot, &audio_config) {
                    Ok(data) => data,
                    Err(_) => continue,
                };

                // Write to the export file
                if let Ok(path_guard) = flac_export_path.lock() {
                    if let Some(ref path) = *path_guard {
                        if let Ok(mut file) = File::create(path) {
                            if file.write_all(&compressed).is_ok() {
                                encoded_bytes.store(compressed.len() as u64, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
        });

        if let Ok(mut h) = state.flac_thread.lock() {
            *h = Some(handle);
        }
    } else {
        // ── Raw WAV mode ──────────────────────────────────────────────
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
    }

    let writer_callback_clone = Arc::clone(&state.writer);
    let is_paused_clone = Arc::clone(&state.is_paused);
    let encoded_bytes_clone = Arc::clone(&state.encoded_bytes);
    let raw_bytes_clone = Arc::clone(&state.raw_bytes);
    let sample_buffer_clone = Arc::clone(&state.sample_buffer);
    let use_codec_clone = Arc::clone(&state.use_codec);

    let process_samples = move |data: &[i16]| {
        if is_paused_clone.load(Ordering::Relaxed) {
            return;
        }

        let sample_count = data.len() as u64;
        raw_bytes_clone.fetch_add(sample_count * 2, Ordering::Relaxed);

        let using_codec = use_codec_clone.load(Ordering::Relaxed);

        if using_codec {
            // FLAC mode: buffer samples; background thread encodes periodically
            if let Ok(mut buf) = sample_buffer_clone.lock() {
                buf.extend_from_slice(data);
            }
        } else {
            // WAV mode: write samples directly
            encoded_bytes_clone.fetch_add(sample_count * 2, Ordering::Relaxed);
            if let Ok(mut guard) = writer_callback_clone.lock() {
                if let Some(ref mut wav_writer) = *guard {
                    for &sample in data {
                        let _ = wav_writer.write_sample(sample);
                    }
                }
            }
        }
    };

    let callback_func = process_samples.clone();
    let i16_callback = move |data: &[i16], _: &cpal::InputCallbackInfo| {
        callback_func(data);
    };

    let stream = match sample_format {
        cpal::SampleFormat::I16 => device.build_input_stream(
            &config, i16_callback,
            move |err| { eprintln!("Stream error: {}", err); },
            None,
        ),
        cpal::SampleFormat::I32 => device.build_input_stream(
            &config,
            move |data: &[i32], _: &cpal::InputCallbackInfo| {
                let i16_buffer: Vec<i16> = data.iter().map(|&s| i16::from_sample(s)).collect();
                process_samples(&i16_buffer);
            },
            move |err| { eprintln!("Stream error: {}", err); },
            None,
        ),
        cpal::SampleFormat::F32 => device.build_input_stream(
            &config,
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                let i16_buffer: Vec<i16> = data.iter().map(|&s| i16::from_sample(s)).collect();
                process_samples(&i16_buffer);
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
fn stop_recording(
    state: tauri::State<'_, AudioRecorderState>,
    export_path: String,
) -> Result<(), String> {
    // Drop the audio stream
    if let Ok(mut s) = state.stream.lock() {
        *s = None;
    }

    let using_codec = state.use_codec.load(Ordering::SeqCst);

    if using_codec {
        // ── FLAC mode: stop background thread, do final encode + write ──
        state.flac_stop_flag.store(true, Ordering::SeqCst);

        if let Ok(mut h) = state.flac_thread.lock() {
            if let Some(handle) = h.take() {
                let _ = handle.join();
            }
        }

        // Final encode of whatever remains in the buffer
        let buffer = state.sample_buffer.lock().map_err(|e| e.to_string())?;
        let encoded = encode_flac_to_vec(&buffer, &state.audio_config)?;

        let mut file = File::create(&export_path)
            .map_err(|e| format!("Failed to create FLAC file: {}", e))?;
        file.write_all(&encoded)
            .map_err(|e| format!("Failed to write FLAC data: {}", e))?;
        file.flush().map_err(|e| format!("Failed to flush FLAC file: {}", e))?;

        state.encoded_bytes.store(encoded.len() as u64, Ordering::SeqCst);
    } else {
        // ── WAV mode: finalize hound writer ───────────────────────────
        if let Ok(mut w) = state.writer.lock() {
            if let Some(wav_writer) = w.take() {
                wav_writer.finalize().map_err(|e| format!("Failed to finalize WAV file: {}", e))?;
            }
        }
    }

    Ok(())
}

#[tauri::command]
fn get_file_sizes(
    state: tauri::State<'_, AudioRecorderState>,
) -> Result<FileSizesResponse, String> {
    let encoded = state.encoded_bytes.load(Ordering::Relaxed);
    let raw = state.raw_bytes.load(Ordering::Relaxed);
    let using_codec = state.use_codec.load(Ordering::Relaxed);

    // WAV mode: encoded_bytes mirrors raw PCM in real-time.
    // FLAC mode: encoded_bytes gets updated by the background thread
    // every ~500ms with the actual compressed file size.
    let encoding_complete = !using_codec || encoded > 0;

    Ok(FileSizesResponse {
        encoded_bytes: encoded,
        raw_bytes: raw,
        encoding_complete,
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(AudioRecorderState {
            writer: Arc::new(Mutex::new(None)),
            stream: Arc::new(Mutex::new(None)),
            is_paused: Arc::new(AtomicBool::new(false)),
            encoded_bytes: Arc::new(AtomicU64::new(0)),
            raw_bytes: Arc::new(AtomicU64::new(0)),
            sample_buffer: Arc::new(Mutex::new(Vec::new())),
            use_codec: Arc::new(AtomicBool::new(false)),
            audio_config: Arc::new(Mutex::new(None)),
            flac_export_path: Arc::new(Mutex::new(None)),
            flac_stop_flag: Arc::new(AtomicBool::new(false)),
            flac_thread: Arc::new(Mutex::new(None)),
        })
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            get_audio_devices,
            start_recording,
            stop_recording,
            toggle_pause,
            get_file_sizes
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
