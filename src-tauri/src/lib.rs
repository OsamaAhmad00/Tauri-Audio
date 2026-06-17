use std::cell::UnsafeCell;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::Sample;
use flacenc::bitsink::ByteSink;
use flacenc::component::BitRepr;
use flacenc::error::Verify;
use flacenc::source::Fill;
use hound::{WavReader, WavWriter};

const FLAC_BLOCK: usize = 4096;
const OPUS_FRAME_MS: usize = 20;
const RING_CAP: usize = 1 << 18;

// ── Lock-free SPSC ring buffer ──────────────────────────────

struct Ring {
    buf: Box<[UnsafeCell<i16>]>,
    head: AtomicUsize,
    tail: AtomicUsize,
    mask: usize,
}

unsafe impl Sync for Ring {}

impl Ring {
    fn new(capacity: usize) -> Self {
        let cap = capacity.next_power_of_two();
        let buf = (0..cap).map(|_| UnsafeCell::new(0i16)).collect();
        Self {
            buf,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            mask: cap - 1,
        }
    }

    fn push(&self, src: &[i16]) -> usize {
        let h = self.head.load(Ordering::Relaxed);
        let t = self.tail.load(Ordering::Acquire);
        let free = self.buf.len() - (h - t);
        let n = src.len().min(free);
        if n == 0 {
            return 0;
        }
        let start = h & self.mask;
        let end = start + n;
        unsafe {
            let ptr = self.buf.as_ptr() as *mut i16;
            if end <= self.buf.len() {
                std::ptr::copy_nonoverlapping(src.as_ptr(), ptr.add(start), n);
            } else {
                let first = self.buf.len() - start;
                std::ptr::copy_nonoverlapping(src.as_ptr(), ptr.add(start), first);
                std::ptr::copy_nonoverlapping(src.as_ptr().add(first), ptr, n - first);
            }
        }
        self.head.store(h + n, Ordering::Release);
        n
    }

    fn pop_into(&self, dst: &mut [i16]) -> usize {
        let t = self.tail.load(Ordering::Relaxed);
        let h = self.head.load(Ordering::Acquire);
        let avail = h - t;
        let n = dst.len().min(avail);
        if n == 0 {
            return 0;
        }
        let start = t & self.mask;
        let end = start + n;
        unsafe {
            let ptr = self.buf.as_ptr() as *const i16;
            if end <= self.buf.len() {
                std::ptr::copy_nonoverlapping(ptr.add(start), dst.as_mut_ptr(), n);
            } else {
                let first = self.buf.len() - start;
                std::ptr::copy_nonoverlapping(ptr.add(start), dst.as_mut_ptr(), first);
                std::ptr::copy_nonoverlapping(ptr, dst.as_mut_ptr().add(first), n - first);
            }
        }
        self.tail.store(t + n, Ordering::Release);
        n
    }

    fn available(&self) -> usize {
        let h = self.head.load(Ordering::Acquire);
        let t = self.tail.load(Ordering::Relaxed);
        h.saturating_sub(t)
    }
}

// ── Shared state ────────────────────────────────────────────

struct AudioRecorderState {
    writer: Arc<std::sync::Mutex<Option<WavWriter<BufWriter<File>>>>>,
    stream: Arc<std::sync::Mutex<Option<cpal::Stream>>>,
    is_paused: Arc<AtomicBool>,
    encoded_bytes: Arc<AtomicU64>,
    raw_bytes: Arc<AtomicU64>,
    ring: Arc<Ring>,
    codec: Arc<std::sync::Mutex<Codec>>,
    stop_flag: Arc<AtomicBool>,
    bg_thread: Arc<std::sync::Mutex<Option<JoinHandle<()>>>>,
    encoded_sample_count: Arc<AtomicU64>,
    scratch: Arc<std::sync::Mutex<Vec<i16>>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Codec {
    Wav,
    Flac,
    Opus,
}

impl Codec {
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "wav" => Ok(Self::Wav),
            "flac" => Ok(Self::Flac),
            "opus" => Ok(Self::Opus),
            _ => Err(format!("Unknown codec: {s}")),
        }
    }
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

// ── FLAC encoder ────────────────────────────────────────────

struct FlacEnc {
    i32_buf: Vec<i32>,
    framebuf: flacenc::source::FrameBuf,
    sink: ByteSink,
    hdr_sink: ByteSink,
    config: flacenc::error::Verified<flacenc::config::Encoder>,
    stream_info: flacenc::component::StreamInfo,
    min_block: usize,
}

impl FlacEnc {
    fn new(ch: usize, rate: usize, blk: usize) -> Result<Self, String> {
        let framebuf = flacenc::source::FrameBuf::with_size(ch, blk)
            .map_err(|e| format!("FLAC FrameBuf: {e:?}"))?;
        let config = flacenc::config::Encoder::default()
            .into_verified()
            .map_err(|e| format!("FLAC config: {e:?}"))?;
        let stream_info = flacenc::component::StreamInfo::new(rate, ch, 16)
            .map_err(|e| format!("FLAC StreamInfo: {e:?}"))?;
        Ok(Self {
            i32_buf: Vec::with_capacity(blk * ch),
            framebuf,
            sink: ByteSink::with_capacity(blk * ch * 2),
            hdr_sink: ByteSink::with_capacity(64),
            config,
            stream_info,
            min_block: blk,
        })
    }

    fn encode(&mut self, chunk: &[i16], fnum: usize) -> Result<&[u8], String> {
        let n = chunk.len();
        if self.i32_buf.len() < n {
            self.i32_buf.resize(n, 0i32);
        }
        for (d, s) in self.i32_buf.iter_mut().zip(chunk) {
            *d = *s as i32;
        }
        let blk = n / self.stream_info.channels();
        if self.framebuf.size() != blk {
            self.framebuf.resize(blk);
        }
        self.framebuf
            .fill_interleaved(&self.i32_buf[..n])
            .map_err(|e| format!("FLAC fill: {e:?}"))?;
        let frame = flacenc::encode_fixed_size_frame(
            &self.config,
            &self.framebuf,
            fnum,
            &self.stream_info,
        )
        .map_err(|e| format!("FLAC frame: {e:?}"))?;
        self.sink.clear();
        frame.write(&mut self.sink).ok();
        if blk < self.min_block {
            self.min_block = blk;
        }
        Ok(self.sink.as_slice())
    }

    fn header(&mut self, total: usize) -> &[u8] {
        let mut info = self.stream_info.clone();
        info.set_total_samples(total);
        let min = if total == 0 {
            FLAC_BLOCK
        } else {
            self.min_block.max(16)
        };
        let _ = info.set_block_sizes(min, FLAC_BLOCK);
        let stream = flacenc::component::Stream::with_stream_info(info);
        self.hdr_sink.clear();
        stream.write(&mut self.hdr_sink).ok();
        self.hdr_sink.as_slice()
    }
}

// ── Opus encoder ────────────────────────────────────────────

struct OpusEnc {
    enc: opus::Encoder,
    pkt: Vec<u8>,
    mix_buf: Vec<i16>,
    granule: usize,
    frame_samples: usize,
    out_ch: usize,
    in_ch: usize,
    rate: usize,
}

impl OpusEnc {
    fn new(device_channels: usize, rate: usize) -> Result<Self, String> {
        let out_ch = if device_channels >= 2 { 2 } else { 1 };
        let ch_enum = match out_ch {
            1 => opus::Channels::Mono,
            _ => opus::Channels::Stereo,
        };
        let enc = opus::Encoder::new(rate as u32, ch_enum, opus::Application::Audio)
            .map_err(|e| format!("Opus init: {e}"))?;
        let frame_size = rate * OPUS_FRAME_MS / 1000;
        Ok(Self {
            enc,
            pkt: Vec::with_capacity(1275 * out_ch),
            mix_buf: Vec::with_capacity(frame_size * out_ch),
            granule: 0,
            frame_samples: frame_size,
            out_ch,
            in_ch: device_channels,
            rate,
        })
    }

    fn encode(&mut self, pcm: &[i16]) -> Result<&[u8], String> {
        let max_pkt = 1275 * self.out_ch;
        self.pkt.resize(max_pkt, 0u8);

        let frame_size = self.frame_samples;
        let in_ch = self.in_ch;
        let out_ch = self.out_ch;

        let written = if in_ch == out_ch {
            self.enc
                .encode(pcm, &mut self.pkt)
                .map_err(|e| format!("Opus: {e}"))?
        } else if out_ch == 1 {
            let needed = frame_size;
            if self.mix_buf.len() < needed {
                self.mix_buf.resize(needed, 0i16);
            }
            for i in 0..frame_size {
                let mut sum: i32 = 0;
                for c in 0..in_ch {
                    sum += pcm[i * in_ch + c] as i32;
                }
                self.mix_buf[i] = (sum / in_ch as i32) as i16;
            }
            self.enc
                .encode(&self.mix_buf[..needed], &mut self.pkt)
                .map_err(|e| format!("Opus: {e}"))?
        } else {
            let even_count = (in_ch + 1) / 2;
            let odd_count = in_ch / 2;
            let needed = frame_size * 2;
            if self.mix_buf.len() < needed {
                self.mix_buf.resize(needed, 0i16);
            }
            for i in 0..frame_size {
                let base = i * in_ch;
                let mut l_sum: i32 = 0;
                let mut r_sum: i32 = 0;
                for c in 0..in_ch {
                    let s = pcm[base + c] as i32;
                    if c % 2 == 0 {
                        l_sum += s;
                    } else {
                        r_sum += s;
                    }
                }
                self.mix_buf[i * 2] = (l_sum / even_count as i32) as i16;
                self.mix_buf[i * 2 + 1] = (r_sum / odd_count as i32) as i16;
            }
            self.enc
                .encode(&self.mix_buf[..needed], &mut self.pkt)
                .map_err(|e| format!("Opus: {e}"))?
        };
        self.pkt.truncate(written);
        self.granule += self.frame_samples;
        Ok(&self.pkt)
    }

    fn granule(&self) -> u64 {
        self.granule as u64
    }

    fn opus_head(&self) -> Vec<u8> {
        let pre_skip: u16 = 3840;
        let mut h = Vec::with_capacity(19);
        h.extend_from_slice(b"OpusHead");
        h.push(1);
        h.push(self.out_ch as u8);
        h.extend_from_slice(&pre_skip.to_le_bytes());
        h.extend_from_slice(&(self.rate as u32).to_le_bytes());
        h.extend_from_slice(&0u16.to_le_bytes());
        h.push(0);
        h
    }

    fn opus_tags() -> Vec<u8> {
        let vendor = b"tauri-recorder";
        let mut t = Vec::with_capacity(8 + vendor.len() + 4);
        t.extend_from_slice(b"OpusTags");
        t.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        t.extend_from_slice(vendor);
        t.extend_from_slice(&0u32.to_le_bytes());
        t
    }
}

// ── Minimal Ogg page writer ─────────────────────────────────

struct OggWriter<W: Write> {
    w: W,
    page_seq: u32,
}

impl<W: Write> OggWriter<W> {
    fn new(w: W) -> Self {
        Self { w, page_seq: 0 }
    }

    fn with_seq(w: W, seq: u32) -> Self {
        Self { w, page_seq: seq }
    }

    fn write_page(&mut self, packet: &[u8], granule: u64) -> std::io::Result<()> {
        let nseg = (packet.len() + 254) / 255;
        let mut page = Vec::with_capacity(27 + nseg + packet.len());

        page.extend_from_slice(b"OggS");
        page.push(0);
        let mut flags: u8 = 0;
        if self.page_seq == 0 {
            flags |= 0x02;
        }
        page.push(flags);
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&1u32.to_le_bytes());
        page.extend_from_slice(&self.page_seq.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes());
        page.push(nseg as u8);

        let mut rem = packet.len();
        for _ in 0..nseg {
            let sz = rem.min(255);
            page.push(sz as u8);
            rem -= sz;
        }
        page.extend_from_slice(packet);

        let crc = crc32(&page);
        page[22..26].copy_from_slice(&crc.to_le_bytes());

        self.w.write_all(&page)?;
        self.page_seq += 1;
        Ok(())
    }

    fn into_inner(self) -> W {
        self.w
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &byte in data {
        crc ^= (byte as u32) << 24;
        for _ in 0..8 {
            crc = if (crc & 0x8000_0000) != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

// ── Helpers ─────────────────────────────────────────────────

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

// ── Tauri commands ──────────────────────────────────────────

#[tauri::command]
fn get_audio_devices() -> Result<AudioDevicesResponse, String> {
    let host = get_audio_host();
    let devices = host
        .input_devices()
        .map_err(|e| format!("Inputs: {e}"))?;
    let mut names = Vec::new();
    for d in devices {
        if let Ok(n) = d.name() {
            names.push(n);
        }
    }
    let def = host.default_input_device().and_then(|d| d.name().ok());
    Ok(AudioDevicesResponse {
        devices: names,
        default_device: def,
    })
}

#[tauri::command]
fn start_recording(
    state: tauri::State<'_, AudioRecorderState>,
    export_path: String,
    device_name: String,
    codec_name: String,
) -> Result<(), String> {
    let codec = Codec::from_str(&codec_name)?;

    // Stop previous session
    state.stop_flag.store(true, Ordering::SeqCst);
    if let Ok(mut h) = state.bg_thread.lock() {
        if let Some(h) = h.take() {
            let _ = h.join();
        }
    }
    state.stop_flag.store(false, Ordering::SeqCst);

    state.is_paused.store(false, Ordering::SeqCst);
    state.encoded_bytes.store(0, Ordering::SeqCst);
    state.raw_bytes.store(0, Ordering::SeqCst);
    state.encoded_sample_count.store(0, Ordering::SeqCst);
    *state.codec.lock().map_err(|e| e.to_string())? = codec;
    let mut drain = vec![0i16; RING_CAP];
    while state.ring.pop_into(&mut drain) > 0 {}

    // Find device
    let host = get_audio_host();
    let device = host
        .input_devices()
        .map_err(|e| format!("Devices: {e}"))?
        .find(|d| d.name().map_or(false, |n| n == device_name))
        .or_else(|| host.default_input_device())
        .ok_or("Device not found")?;

    let sup = device
        .default_input_config()
        .map_err(|e| format!("Config: {e}"))?;
    let sfmt = sup.sample_format();
    let cfg = sup.config();
    let rate = cfg.sample_rate.0 as usize;
    let ch = cfg.channels as usize;

    match codec {
        Codec::Wav => {
            let file =
                File::create(&export_path).map_err(|e| format!("File: {e}"))?;
            let w = WavWriter::new(BufWriter::new(file), hound::WavSpec {
                channels: cfg.channels,
                sample_rate: rate as u32,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            })
            .map_err(|e| format!("WAV: {e}"))?;
            state.writer.lock().map_err(|e| e.to_string())?.replace(w);
        }
        Codec::Flac => {
            let blk = FLAC_BLOCK;
            let mut enc = FlacEnc::new(ch, rate, blk)?;
            let hdr = enc.header(0).to_vec();
            File::create(&export_path)
                .and_then(|mut f| f.write_all(&hdr))
                .map_err(|e| format!("FLAC hdr: {e}"))?;

            let ring = Arc::clone(&state.ring);
            let eb = Arc::clone(&state.encoded_bytes);
            let esc = Arc::clone(&state.encoded_sample_count);
            let sf = Arc::clone(&state.stop_flag);
            let ip = Arc::clone(&state.is_paused);
            let path = export_path.clone();

            let h = thread::spawn(move || {
                flac_consumer(enc, ring, eb, esc, sf, ip, &path, ch, rate, blk);
            });
            state.bg_thread.lock().map_err(|e| e.to_string())?.replace(h);
        }
        Codec::Opus => {
            if ![8000, 12000, 16000, 24000, 48000].contains(&rate) {
                return Err(format!(
                    "Opus requires 8/12/16/24/48 kHz sample rate, got {rate} Hz"
                ));
            }
            let enc = OpusEnc::new(ch, rate)?;

            let file =
                File::create(&export_path).map_err(|e| format!("File: {e}"))?;
            let mut ow = OggWriter::new(file);
            ow.write_page(&enc.opus_head(), 0)
                .map_err(|e| format!("Ogg head: {e}"))?;
            ow.write_page(&OpusEnc::opus_tags(), 0)
                .map_err(|e| format!("Ogg tags: {e}"))?;
            let file = ow.into_inner();

            let ring = Arc::clone(&state.ring);
            let eb = Arc::clone(&state.encoded_bytes);
            let esc = Arc::clone(&state.encoded_sample_count);
            let sf = Arc::clone(&state.stop_flag);
            let ip = Arc::clone(&state.is_paused);

            let h = thread::spawn(move || {
                opus_consumer(enc, file, ring, eb, esc, sf, ip);
            });
            state.bg_thread.lock().map_err(|e| e.to_string())?.replace(h);
        }
    }

    // ── Audio callback ─────────────────────────────────────
    let ring = Arc::clone(&state.ring);
    let ip = Arc::clone(&state.is_paused);
    let rb = Arc::clone(&state.raw_bytes);
    let ccodec = *state.codec.lock().map_err(|e| e.to_string())?;
    let writer = Arc::clone(&state.writer);
    let eb = Arc::clone(&state.encoded_bytes);

    let on_i16 = move |data: &[i16]| {
        if ip.load(Ordering::Relaxed) {
            return;
        }
        rb.fetch_add(data.len() as u64 * 2, Ordering::Relaxed);
        match ccodec {
            Codec::Wav => {
                eb.fetch_add(data.len() as u64 * 2, Ordering::Relaxed);
                if let Ok(mut w) = writer.lock() {
                    if let Some(ref mut wav) = *w {
                        for &s in data {
                            let _ = wav.write_sample(s);
                        }
                    }
                }
            }
            _ => {
                ring.push(data);
            }
        }
    };

    let on_i16_cb = move |data: &[i16], _: &_| on_i16(data);

    let scratch2 = Arc::clone(&state.scratch);
    let ip2 = Arc::clone(&state.is_paused);
    let rb2 = Arc::clone(&state.raw_bytes);
    let ring2 = Arc::clone(&state.ring);

    let stream: cpal::Stream = match sfmt {
        cpal::SampleFormat::I16 => device.build_input_stream(
            &cfg,
            on_i16_cb,
            |e| eprintln!("Stream: {e}"),
            None,
        ),
        cpal::SampleFormat::I32 => device.build_input_stream(
            &cfg,
            move |d: &[i32], _: &_| {
                if ip2.load(Ordering::Relaxed) {
                    return;
                }
                rb2.fetch_add(d.len() as u64 * 4, Ordering::Relaxed);
                let mut scr = scratch2.lock().unwrap();
                let n = d.len();
                if scr.len() < n {
                    scr.resize(n, 0i16);
                }
                for (dst, s) in scr.iter_mut().zip(d) {
                    *dst = i16::from_sample(*s);
                }
                ring2.push(&scr[..n]);
            },
            |e| eprintln!("Stream: {e}"),
            None,
        ),
        cpal::SampleFormat::F32 => device.build_input_stream(
            &cfg,
            move |d: &[f32], _: &_| {
                if ip2.load(Ordering::Relaxed) {
                    return;
                }
                rb2.fetch_add(d.len() as u64 * 4, Ordering::Relaxed);
                let mut scr = scratch2.lock().unwrap();
                let n = d.len();
                if scr.len() < n {
                    scr.resize(n, 0i16);
                }
                for (dst, s) in scr.iter_mut().zip(d) {
                    *dst = i16::from_sample(*s);
                }
                ring2.push(&scr[..n]);
            },
            |e| eprintln!("Stream: {e}"),
            None,
        ),
        _ => return Err("Unsupported sample format".into()),
    }
    .map_err(|e| format!("Build stream: {e}"))?;

    stream
        .play()
        .map_err(|e| format!("Stream play: {e}"))?;
    state
        .stream
        .lock()
        .map_err(|e| e.to_string())?
        .replace(stream);
    Ok(())
}

#[tauri::command]
fn toggle_pause(state: tauri::State<'_, AudioRecorderState>) -> Result<bool, String> {
    let cur = state.is_paused.load(Ordering::SeqCst);
    state.is_paused.store(!cur, Ordering::SeqCst);
    Ok(!cur)
}

#[tauri::command]
fn stop_recording(
    state: tauri::State<'_, AudioRecorderState>,
    _export_path: String,
) -> Result<(), String> {
    state.stream.lock().map_err(|e| e.to_string())?.take();
    let c = *state.codec.lock().map_err(|e| e.to_string())?;
    match c {
        Codec::Wav => {
            if let Some(wav) = state.writer.lock().map_err(|e| e.to_string())?.take() {
                wav.finalize().map_err(|e| format!("WAV: {e}"))?;
            }
        }
        _ => {
            state.stop_flag.store(true, Ordering::SeqCst);
            if let Some(h) = state.bg_thread.lock().map_err(|e| e.to_string())?.take() {
                let _ = h.join();
            }
        }
    }
    Ok(())
}

#[tauri::command]
fn get_file_sizes(
    state: tauri::State<'_, AudioRecorderState>,
) -> Result<FileSizesResponse, String> {
    let enc = state.encoded_bytes.load(Ordering::Relaxed);
    let raw = state.raw_bytes.load(Ordering::Relaxed);
    let c = *state.codec.lock().unwrap();
    Ok(FileSizesResponse {
        encoded_bytes: enc,
        raw_bytes: raw,
        encoding_complete: matches!(c, Codec::Wav) || enc > 0,
    })
}

// ── File metadata ───────────────────────────────────────────

#[derive(serde::Serialize)]
struct FileMeta {
    size: u64,
}

#[tauri::command]
fn get_file_meta(path: String) -> Result<FileMeta, String> {
    let meta = std::fs::metadata(&path).map_err(|e| format!("Stat: {e}"))?;
    Ok(FileMeta { size: meta.len() })
}

// ── File converter ──────────────────────────────────────────

#[derive(serde::Serialize)]
struct ConvertResult {
    input_bytes: u64,
    output_bytes: u64,
}

#[tauri::command]
async fn convert_file(
    input_path: String,
    output_path: String,
    codec_name: String,
) -> Result<ConvertResult, String> {
    let input_bytes = std::fs::metadata(&input_path)
        .map_err(|e| format!("Stat input: {e}"))?
        .len();

    // Offload CPU-bound work to blocking thread pool (move owned Strings)
    let inp = input_path.clone();
    let out = output_path.clone();
    let cdc = codec_name.clone();
    let result = tokio::task::spawn_blocking(move || {
        convert_sync(&inp, &out, &cdc)
    })
    .await
    .map_err(|e| format!("Join: {e}"))??;

    let output_bytes = std::fs::metadata(&output_path)
        .map_err(|e| format!("Stat output: {e}"))?
        .len();

    Ok(ConvertResult {
        input_bytes,
        output_bytes,
    })
}

fn convert_sync(input_path: &str, output_path: &str, codec_name: &str) -> Result<(), String> {
    let codec = Codec::from_str(codec_name)?;
    if matches!(codec, Codec::Wav) {
        return Err("Conversion target must be FLAC or Opus".into());
    }

    let mut reader = WavReader::open(input_path)
        .map_err(|e| format!("Open WAV: {e}"))?;
    let spec = reader.spec();
    let ch = spec.channels as usize;
    let rate = spec.sample_rate as usize;

    if spec.bits_per_sample != 16 || spec.sample_format != hound::SampleFormat::Int {
        return Err("Only 16-bit integer WAV files are supported".into());
    }

    let samples: Vec<i16> = reader
        .samples::<i16>()
        .collect::<Result<Vec<i16>, _>>()
        .map_err(|e| format!("Read WAV: {e}"))?;

    match codec {
        Codec::Wav => unreachable!(),
        Codec::Flac => {
            let blk = FLAC_BLOCK;
            let mut enc = FlacEnc::new(ch, rate, blk)?;
            let hdr = enc.header(0).to_vec();
            let mut file =
                File::create(output_path).map_err(|e| format!("Create: {e}"))?;
            file.write_all(&hdr)
                .map_err(|e| format!("Write hdr: {e}"))?;

            let chunk_n = blk * ch;
            let mut pos = 0;
            let mut fnum = 0;
            while pos + chunk_n <= samples.len() {
                let fb = enc
                    .encode(&samples[pos..pos + chunk_n], fnum)
                    .map_err(|e| format!("FLAC: {e}"))?;
                file.write_all(fb).map_err(|e| format!("Write: {e}"))?;
                pos += chunk_n;
                fnum += 1;
            }
            let rem = samples.len() - pos;
            if rem >= ch && rem / ch >= 16 {
                let used = (rem / ch) * ch;
                let fb = enc
                    .encode(&samples[pos..pos + used], fnum)
                    .map_err(|e| format!("FLAC final: {e}"))?;
                file.write_all(fb).map_err(|e| format!("Write: {e}"))?;
                pos += used;
            }
            let total = pos / ch;
            let hdr = enc.header(total).to_vec();
            file.seek(SeekFrom::Start(0))
                .map_err(|e| format!("Seek: {e}"))?;
            file.write_all(&hdr)
                .map_err(|e| format!("Write hdr: {e}"))?;
        }
        Codec::Opus => {
            if ![8000, 12000, 16000, 24000, 48000].contains(&rate) {
                return Err(format!(
                    "Opus requires 8/12/16/24/48 kHz, got {rate} Hz"
                ));
            }
            let mut enc = OpusEnc::new(ch, rate)?;
            let mut file =
                File::create(output_path).map_err(|e| format!("Create: {e}"))?;
            let mut ow = OggWriter::new(file);
            ow.write_page(&enc.opus_head(), 0)
                .map_err(|e| format!("Ogg: {e}"))?;
            ow.write_page(&OpusEnc::opus_tags(), 0)
                .map_err(|e| format!("Ogg: {e}"))?;

            let frame_n = enc.frame_samples * enc.in_ch;
            let mut pos = 0;
            while pos + frame_n <= samples.len() {
                let post_granule = enc.granule() + enc.frame_samples as u64;
                let pkt = enc
                    .encode(&samples[pos..pos + frame_n])
                    .map_err(|e| format!("Opus: {e}"))?;
                ow.write_page(pkt, post_granule)
                    .map_err(|e| format!("Ogg: {e}"))?;
                pos += frame_n;
            }
            let rem = samples.len() - pos;
            if rem > 0 {
                let mut padded = vec![0i16; frame_n];
                padded[..rem].copy_from_slice(&samples[pos..]);
                let post_granule = enc.granule() + enc.frame_samples as u64;
                let pkt = enc.encode(&padded)
                    .map_err(|e| format!("Opus final: {e}"))?;
                ow.write_page(pkt, post_granule)
                    .map_err(|e| format!("Ogg: {e}"))?;
            }
            let file = ow.into_inner();
            let _ = file.sync_all();
        }
    }
    Ok(())
}

// ── FLAC consumer ───────────────────────────────────────────

fn flac_consumer(
    mut enc: FlacEnc,
    ring: Arc<Ring>,
    encoded_bytes: Arc<AtomicU64>,
    encoded_sample_count: Arc<AtomicU64>,
    stop_flag: Arc<AtomicBool>,
    is_paused: Arc<AtomicBool>,
    path: &str,
    ch: usize,
    rate: usize,
    blk: usize,
) {
    let mut file = match File::options().write(true).open(path) {
        Ok(f) => f,
        Err(_) => return,
    };
    file.seek(SeekFrom::End(0)).ok();

    let chunk_n = blk * ch;
    let mut snap = Vec::<i16>::with_capacity(rate * ch / 2);
    let mut tmp = vec![0i16; RING_CAP];
    let mut fnum: usize = 0;

    loop {
        if stop_flag.load(Ordering::Relaxed) && ring.available() == 0 {
            break;
        }
        if is_paused.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(20));
            continue;
        }

        let n = ring.pop_into(&mut tmp);
        if n == 0 {
            thread::sleep(Duration::from_millis(5));
            continue;
        }

        let off = snap.len();
        if snap.len() < off + n {
            snap.resize(off + n, 0i16);
        }
        snap[off..off + n].copy_from_slice(&tmp[..n]);

        let mut pos = 0;
        while pos + chunk_n <= snap.len() {
            let fb = match enc.encode(&snap[pos..pos + chunk_n], fnum) {
                Ok(b) => b,
                Err(_) => break,
            };
            let _ = file.write_all(fb);
            encoded_bytes.fetch_add(fb.len() as u64, Ordering::Relaxed);
            encoded_sample_count.fetch_add(chunk_n as u64, Ordering::Relaxed);
            pos += chunk_n;
            fnum += 1;
        }
        if pos > 0 {
            let keep = snap.len() - pos;
            snap.copy_within(pos.., 0);
            snap.truncate(keep);
        }
    }

    // Final partial frame
    if snap.len() >= ch && snap.len() / ch >= 16 {
        let used = (snap.len() / ch) * ch;
        if let Ok(fb) = enc.encode(&snap[..used], fnum) {
            let _ = file.write_all(fb);
            encoded_bytes.fetch_add(fb.len() as u64, Ordering::Relaxed);
            encoded_sample_count.fetch_add(used as u64, Ordering::Relaxed);
        }
    }

    let total = encoded_sample_count.load(Ordering::Relaxed) as usize / ch;
    let hdr = enc.header(total).to_vec();
    file.seek(SeekFrom::Start(0)).ok();
    let _ = file.write_all(&hdr);
    let _ = file.flush();
    if let Ok(m) = file.metadata() {
        encoded_bytes.store(m.len(), Ordering::Relaxed);
    }
}

// ── Opus consumer ───────────────────────────────────────────

fn opus_consumer(
    mut enc: OpusEnc,
    file: File,
    ring: Arc<Ring>,
    encoded_bytes: Arc<AtomicU64>,
    encoded_sample_count: Arc<AtomicU64>,
    stop_flag: Arc<AtomicBool>,
    is_paused: Arc<AtomicBool>,
) {
    let mut ow = OggWriter::with_seq(file, 2);

    let frame_n = enc.frame_samples * enc.in_ch;
    let mut snap = Vec::<i16>::with_capacity(enc.rate * enc.in_ch / 2);
    let mut tmp = vec![0i16; RING_CAP];

    loop {
        if stop_flag.load(Ordering::Relaxed) && ring.available() == 0 {
            break;
        }
        if is_paused.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(20));
            continue;
        }

        let n = ring.pop_into(&mut tmp);
        if n == 0 {
            thread::sleep(Duration::from_millis(5));
            continue;
        }

        let off = snap.len();
        if off + n > snap.len() {
            snap.resize(off + n, 0i16);
        }
        snap[off..off + n].copy_from_slice(&tmp[..n]);

        let mut pos = 0;
        while pos + frame_n <= snap.len() {
            let post_granule = enc.granule() + enc.frame_samples as u64;
            let pkt = match enc.encode(&snap[pos..pos + frame_n]) {
                Ok(p) => p,
                Err(_) => break,
            };
            if ow.write_page(pkt, post_granule).is_err() {
                break;
            }
            encoded_bytes.fetch_add(pkt.len() as u64 + 30, Ordering::Relaxed);
            encoded_sample_count.fetch_add(frame_n as u64, Ordering::Relaxed);
            pos += frame_n;
        }
        if pos > 0 {
            let keep = snap.len() - pos;
            snap.copy_within(pos.., 0);
            snap.truncate(keep);
        }
    }

    // Final partial frame — pad to full Opus frame with silence
    if snap.len() > 0 {
        let real = snap.len();
        if snap.len() < frame_n {
            snap.resize(frame_n, 0i16);
        }
        let post_granule = enc.granule() + enc.frame_samples as u64;
        if let Ok(pkt) = enc.encode(&snap[..frame_n]) {
            let _ = ow.write_page(pkt, post_granule);
            encoded_sample_count.fetch_add(real as u64, Ordering::Relaxed);
        }
    }

    let file = ow.into_inner();
    if let Ok(m) = file.metadata() {
        encoded_bytes.store(m.len(), Ordering::Relaxed);
    }
}

// ── Entry ───────────────────────────────────────────────────

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(AudioRecorderState {
            writer: Arc::new(std::sync::Mutex::new(None)),
            stream: Arc::new(std::sync::Mutex::new(None)),
            is_paused: Arc::new(AtomicBool::new(false)),
            encoded_bytes: Arc::new(AtomicU64::new(0)),
            raw_bytes: Arc::new(AtomicU64::new(0)),
            ring: Arc::new(Ring::new(RING_CAP)),
            codec: Arc::new(std::sync::Mutex::new(Codec::Flac)),
            stop_flag: Arc::new(AtomicBool::new(false)),
            bg_thread: Arc::new(std::sync::Mutex::new(None)),
            encoded_sample_count: Arc::new(AtomicU64::new(0)),
            scratch: Arc::new(std::sync::Mutex::new(Vec::with_capacity(4096))),
        })
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            get_audio_devices,
            start_recording,
            stop_recording,
            toggle_pause,
            get_file_sizes,
            convert_file,
            get_file_meta
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
