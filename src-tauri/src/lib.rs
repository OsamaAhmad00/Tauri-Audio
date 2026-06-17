use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::Sample;
use flacenc::bitsink::ByteSink;
use flacenc::component::BitRepr;
use flacenc::error::Verify;
use flacenc::source::Fill;
use hound::WavWriter;

/// FLAC block size: number of per-channel samples per frame.
const FLAC_BLOCK_SIZE: usize = 4096;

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
    /// Number of interleaved samples already encoded to FLAC frames
    encoded_sample_count: Arc<AtomicU64>,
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

/// Encode a slice of i16 interleaved samples into a single FLAC Frame.
/// Returns the frame's byte representation (header + subframes + CRC), NOT a
/// full FLAC stream with STREAMINFO.
fn encode_samples_to_flac_frame(
    samples: &[i16],
    channels: usize,
    sample_rate: usize,
    block_size: usize,
    frame_number: usize,
    flac_config: &flacenc::error::Verified<flacenc::config::Encoder>,
    stream_info: &flacenc::component::StreamInfo,
) -> Result<Vec<u8>, String> {
    let samples_i32: Vec<i32> = samples.iter().map(|&s| s as i32).collect();

    let mut framebuf = flacenc::source::FrameBuf::with_size(channels, block_size)
        .map_err(|e| format!("FrameBuf error: {e:?}"))?;
    framebuf
        .fill_interleaved(&samples_i32)
        .map_err(|e| format!("FrameBuf fill error: {e:?}"))?;

    let frame = flacenc::encode_fixed_size_frame(
        flac_config,
        &framebuf,
        frame_number,
        stream_info,
    )
    .map_err(|e| format!("Frame encoding failed: {e:?}"))?;

    let mut sink = ByteSink::new();
    frame.write(&mut sink).ok();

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
    state.encoded_sample_count.store(0, Ordering::SeqCst);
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
        // ── FLAC mode: spawn background incremental encoder thread ──────
        let channels = config.channels as usize;
        let sample_rate = sample_rate_val as usize;
        let block_size = FLAC_BLOCK_SIZE;

        // Build the encoder config and StreamInfo upfront,
        // setting valid block sizes so strict decoders don't reject the file.
        let flac_config = flacenc::config::Encoder::default()
            .into_verified()
            .map_err(|e| format!("FLAC config error: {e:?}"))?;
        let mut flac_stream_info = flacenc::component::StreamInfo::new(sample_rate, channels, 16)
            .map_err(|e| format!("StreamInfo error: {e:?}"))?;
        flac_stream_info
            .set_block_sizes(block_size, block_size)
            .map_err(|e| format!("set_block_sizes error: {e:?}"))?;

        // Write the FLAC header to the file (with placeholder total_samples=0)
        {
            let header_stream = flacenc::component::Stream::with_stream_info(
                flac_stream_info.clone(),
            );
            let mut sink = ByteSink::new();
            header_stream.write(&mut sink).ok();
            File::create(&export_path)
                .and_then(|mut f| f.write_all(sink.as_slice()))
                .map_err(|e| format!("Failed to write FLAC header: {e}"))?;
        }

        {
            let mut path_guard = state.flac_export_path.lock().map_err(|e| e.to_string())?;
            *path_guard = Some(export_path.clone());
        }

        let sample_buffer = Arc::clone(&state.sample_buffer);
        let encoded_bytes = Arc::clone(&state.encoded_bytes);
        let encoded_sample_count = Arc::clone(&state.encoded_sample_count);
        let flac_export_path = Arc::clone(&state.flac_export_path);
        let stop_flag = Arc::clone(&state.flac_stop_flag);
        let is_paused = Arc::clone(&state.is_paused);

        let handle = thread::spawn(move || {
            // Open file in append mode for writing frames
            let mut file = match flac_export_path.lock()
                .ok()
                .and_then(|g| g.clone())
                .and_then(|path| File::options().append(true).open(&path).ok())
            {
                Some(f) => f,
                None => return,
            };

            // Seek past the header we wrote earlier
            // (header is already on disk; we'll append frames after it)
            if file.seek(SeekFrom::End(0)).is_err() {
                return;
            }

            let mut frame_number: usize = 0;

            loop {
                thread::sleep(Duration::from_millis(500));

                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }

                if is_paused.load(Ordering::Relaxed) {
                    continue;
                }

                // ── Snap new samples out of the buffer quickly, then
                // release the lock before CPU-heavy FLAC encoding.
                // Holding the lock during encoding starves the audio
                // callback and causes dropped samples (audible cuts).
                let new_samples: Vec<i16> = {
                    let buf = match sample_buffer.lock() {
                        Ok(b) => b,
                        Err(_) => continue,
                    };
                    let start = encoded_sample_count.load(Ordering::Relaxed) as usize;
                    if start >= buf.len() {
                        Vec::new()
                    } else {
                        buf[start..].to_vec()
                    }
                }; // lock released here

                if new_samples.is_empty() {
                    continue;
                }

                let chunk_samples = block_size * channels;
                let mut offset = 0usize;

                while offset + chunk_samples <= new_samples.len() {
                    let chunk = &new_samples[offset..offset + chunk_samples];
                    let frame_bytes = match encode_samples_to_flac_frame(
                        chunk,
                        channels,
                        sample_rate,
                        block_size,
                        frame_number,
                        &flac_config,
                        &flac_stream_info,
                    ) {
                        Ok(b) => b,
                        Err(_) => break,
                    };

                    if file.write_all(&frame_bytes).is_err() {
                        break;
                    }
                    let _ = file.flush();

                    encoded_bytes.fetch_add(frame_bytes.len() as u64, Ordering::Relaxed);
                    encoded_sample_count.fetch_add(chunk_samples as u64, Ordering::Relaxed);
                    frame_number += 1;
                    offset += chunk_samples;
                }
            }

            // ── Final encode of remaining samples ──────────────────
            let remaining: Vec<i16> = {
                let buf = match sample_buffer.lock() {
                    Ok(b) => b,
                    Err(_) => return,
                };
                let start = encoded_sample_count.load(Ordering::Relaxed) as usize;
                if start >= buf.len() {
                    Vec::new()
                } else {
                    buf[start..].to_vec()
                }
            };

            if !remaining.is_empty() {
                if let Ok(frame_bytes) = encode_samples_to_flac_frame(
                    &remaining,
                    channels,
                    sample_rate,
                    remaining.len() / channels,
                    frame_number,
                    &flac_config,
                    &flac_stream_info,
                ) {
                    if file.write_all(&frame_bytes).is_ok() {
                        let _ = file.flush();
                        encoded_bytes.fetch_add(frame_bytes.len() as u64, Ordering::Relaxed);
                        encoded_sample_count.fetch_add(remaining.len() as u64, Ordering::Relaxed);
                    }
                }
            }

            // ── Patch the STREAMINFO header with final total_samples ──
            let total_samples = encoded_sample_count.load(Ordering::Relaxed) as usize / channels;

            let mut final_info = flac_stream_info.clone();
            final_info.set_total_samples(total_samples);
            // Re-assert valid block sizes so strict decoders see min <= max.
            // The original flac_stream_info already had set_block_sizes called,
            // but cloning preserves those values.
            let _ = final_info.set_block_sizes(block_size, block_size);

            let final_stream = flacenc::component::Stream::with_stream_info(final_info);
            let mut sink = ByteSink::new();
            final_stream.write(&mut sink).ok();

            if file.seek(SeekFrom::Start(0)).is_ok() {
                let _ = file.write_all(sink.as_slice());
                let _ = file.flush();
            }

            // Final encoded_bytes is the total file size
            if let Ok(metadata) = file.metadata() {
                encoded_bytes.store(metadata.len(), Ordering::Relaxed);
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
    _export_path: String,
) -> Result<(), String> {
    // Drop the audio stream
    if let Ok(mut s) = state.stream.lock() {
        *s = None;
    }

    let using_codec = state.use_codec.load(Ordering::SeqCst);

    if using_codec {
        // ── FLAC mode: signal the background thread to stop ────────────
        state.flac_stop_flag.store(true, Ordering::SeqCst);

        if let Ok(mut h) = state.flac_thread.lock() {
            if let Some(handle) = h.take() {
                let _ = handle.join();
            }
        }
        // encoded_bytes was already set by the bg thread after header patch.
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
            encoded_sample_count: Arc::new(AtomicU64::new(0)),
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
