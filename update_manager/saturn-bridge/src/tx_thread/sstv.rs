// Saturn SSTV integration. Upstream license and attribution files are in
// update_manager/third_party/sstv.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;

use slowrx::{SstvDecoder, SstvEvent};
use sstv::{modes::ROBOT_36, Encoder, RgbPixel, Synthesizer};

use crate::sync_ext::MutexExt;

pub(super) const RATE: u32 = 48_000;
pub(super) const IMAGE_BYTES: usize = 320 * 240 * 3;
pub(super) const TRANSFER_BYTES: usize = 16_384;
const FRAME_SAMPLES: usize = 2048;
const OUTPUT_LEVEL: f32 = 0.5;
const LEAD_SAMPLES: usize = RATE as usize / 8;
const TAIL_SAMPLES: usize = RATE as usize / 4;
pub(super) const MAX_RUN_NS: u64 = 42_000_000_000;

fn robot36(rgb: &[u8]) -> Option<Arc<[i16]>> {
    if rgb.len() != IMAGE_BYTES {
        return None;
    }
    let pixels = rgb
        .chunks_exact(3)
        .map(|rgb| RgbPixel::new(rgb[0], rgb[1], rgb[2]));
    let tones = Encoder::new(ROBOT_36, pixels).ok()?;
    let samples: Vec<_> = std::iter::repeat_n(0, LEAD_SAMPLES)
        .chain(Synthesizer::new(tones, RATE).take(RATE as usize * 39))
        .chain(std::iter::repeat_n(0, TAIL_SAMPLES))
        .collect();
    (samples.len() < RATE as usize * 39).then(|| samples.into())
}

/// Sample cursor owned by the managed TX scheduler. Leading silence while
/// waiting for the key receipt keeps the complete VIS header after key-up.
pub(super) struct Playback {
    waveform: Arc<[i16]>,
    position: usize,
    pilot: [f32; 480],
    pilot_index: usize,
}
impl Playback {
    pub(super) fn new(waveform: Arc<[i16]>) -> Self {
        let pilot = std::array::from_fn(|i| {
            OUTPUT_LEVEL * (std::f32::consts::TAU * 1900. * i as f32 / RATE as f32).sin()
        });
        Self {
            waveform,
            position: 0,
            pilot,
            pilot_index: 0,
        }
    }

    pub(super) fn block(&mut self, keyed: bool, leveling: bool) -> [f32; 512] {
        if leveling {
            return std::array::from_fn(|_| {
                let sample = self.pilot[self.pilot_index];
                self.pilot_index = (self.pilot_index + 1) % self.pilot.len();
                sample
            });
        }
        if !keyed {
            return [0.; 512];
        }
        let mut block = [0.; 512];
        let end = (self.position + block.len()).min(self.waveform.len());
        for (out, sample) in block.iter_mut().zip(&self.waveform[self.position..end]) {
            *out = f32::from(*sample) * (OUTPUT_LEVEL / 32768.);
        }
        self.position = end;
        block
    }

    pub(super) fn finished(&self) -> bool {
        self.position == self.waveform.len()
    }
}

struct Audio {
    generation: u64,
    sequence: u64,
    rate: u32,
    len: usize,
    mono: [f32; FRAME_SAMPLES],
}

pub(super) struct Image {
    pub(super) serial: u64,
    pub(super) mode: String,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) data: Vec<u8>,
}

#[derive(Default)]
struct RxResult {
    client: u64,
    mode: Option<String>,
    image: Option<Image>,
}

#[derive(Default)]
pub(super) struct Upload {
    pub(super) client: u64,
    pub(super) id: u64,
    pub(super) rgb: Vec<u8>,
    pub(super) waveform: Option<Arc<[i16]>>,
    pub(super) busy: bool,
    pub(super) failed: bool,
    pub(super) last_send_id: u64,
}

pub(super) struct Service {
    pub(super) upload: Arc<Mutex<Upload>>,
    listening: AtomicBool,
    generation: Arc<AtomicU64>,
    sequence: AtomicU64,
    encoding: Arc<AtomicBool>,
    audio: Mutex<Option<SyncSender<Audio>>>,
    rx: Arc<Mutex<RxResult>>,
}

impl Default for Service {
    fn default() -> Self {
        Self {
            upload: Arc::default(),
            listening: AtomicBool::new(false),
            generation: Arc::default(),
            sequence: AtomicU64::new(0),
            encoding: Arc::default(),
            audio: Mutex::new(None),
            rx: Arc::default(),
        }
    }
}

impl Service {
    pub(super) fn listen(&self, client: u64) -> std::io::Result<()> {
        let mut sender = self.audio.lock_unpoisoned();
        if sender.is_none() {
            let (tx, rx) = sync_channel(8);
            let result = self.rx.clone();
            let generation = self.generation.clone();
            thread::Builder::new()
                .name("saturn-sstv-rx".into())
                .spawn(move || listen_worker(rx, result, generation))?;
            *sender = Some(tx);
        }
        let mut result = self.rx.lock_unpoisoned();
        self.reset_audio();
        *result = RxResult {
            client,
            ..Default::default()
        };
        self.listening.store(true, Ordering::Release);
        Ok(())
    }

    pub(super) fn stop_receive(&self, client: u64) {
        let mut result = self.rx.lock_unpoisoned();
        if result.client == client {
            self.listening.store(false, Ordering::Release);
            self.reset_audio();
            *result = RxResult::default();
        }
    }

    pub(super) fn reset_audio(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn audio(&self, rate: u32, stereo: &[f32]) {
        if !self.listening.load(Ordering::Acquire) || !stereo.len().is_multiple_of(2) {
            return;
        }
        let Ok(sender) = self.audio.try_lock() else {
            self.sequence.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Some(sender) = &*sender else { return };
        let generation = self.generation.load(Ordering::Acquire);
        for chunk in stereo.chunks(FRAME_SAMPLES * 2) {
            let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
            let mut frame = Audio {
                generation,
                sequence,
                rate,
                len: chunk.len() / 2,
                mono: [0.; FRAME_SAMPLES],
            };
            // The demodulated left channel is tapped before transport gain,
            // Opus encoding and the browser's playback clock correction.
            for (mono, stereo_pair) in frame.mono.iter_mut().zip(chunk.chunks_exact(2)) {
                *mono = stereo_pair[0];
            }
            if sender.try_send(frame).is_err() {
                break;
            }
        }
    }

    pub(super) fn state(&self, client: u64) -> Option<String> {
        let result = self.rx.lock_unpoisoned();
        if result.client != client {
            return None;
        }
        if let Some(image) = &result.image {
            Some(format!(
                "image,{},{},{},{},{}",
                image.serial,
                image.mode,
                image.width,
                image.height,
                image.data.len()
            ))
        } else if let Some(mode) = &result.mode {
            Some(format!("receiving,{mode}"))
        } else {
            Some("listening".into())
        }
    }

    pub(super) fn read(&self, client: u64, serial: u64, offset: usize) -> Option<String> {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let result = self.rx.lock_unpoisoned();
        let image = result.image.as_ref()?;
        if result.client != client || image.serial != serial || offset >= image.data.len() {
            return None;
        }
        let end = offset.saturating_add(TRANSFER_BYTES).min(image.data.len());
        Some(STANDARD.encode(&image.data[offset..end]))
    }

    pub(super) fn disconnect(&self, client: u64) {
        self.stop_receive(client);
        let mut upload = self.upload.lock_unpoisoned();
        if upload.client == client {
            *upload = Upload::default();
        }
    }

    pub(super) fn prepare(&self, client: u64, id: u64, rgb: Vec<u8>) -> std::io::Result<()> {
        if self.encoding.swap(true, Ordering::AcqRel) {
            return Err(std::io::Error::other("SSTV encoder already running"));
        }
        let upload = self.upload.clone();
        let encoding = self.encoding.clone();
        let spawned = thread::Builder::new()
            .name("saturn-sstv-tx-prepare".into())
            .spawn(move || {
                let waveform = robot36(&rgb);
                let mut upload = upload.lock_unpoisoned();
                if upload.client == client && upload.id == id && upload.busy {
                    upload.failed = waveform.is_none();
                    upload.waveform = waveform;
                    upload.busy = false;
                }
                encoding.store(false, Ordering::Release);
            });
        if let Err(error) = spawned {
            self.encoding.store(false, Ordering::Release);
            return Err(error);
        }
        Ok(())
    }
}

fn listen_worker(audio: Receiver<Audio>, result: Arc<Mutex<RxResult>>, current: Arc<AtomicU64>) {
    let mut decoder: Option<SstvDecoder> = None;
    let mut generation = u64::MAX;
    let mut rate = 0;
    let mut serial = 0u64;
    let mut next_sequence = None;
    while let Ok(frame) = audio.recv() {
        if frame.generation != current.load(Ordering::Acquire) {
            continue;
        }
        if generation != frame.generation
            || rate != frame.rate
            || next_sequence != Some(frame.sequence)
        {
            generation = frame.generation;
            rate = frame.rate;
            decoder = SstvDecoder::new(rate).ok();
            result.lock_unpoisoned().mode = None;
        }
        next_sequence = Some(frame.sequence.wrapping_add(1));
        let Some(decoder) = decoder.as_mut() else {
            continue;
        };
        for event in decoder.process(&frame.mono[..frame.len]) {
            let mut result = result.lock_unpoisoned();
            if generation != current.load(Ordering::Acquire) || result.client == 0 {
                break;
            }
            match event {
                SstvEvent::VisDetected { mode, .. } => {
                    result.mode = Some(format!("{mode:?}"));
                    result.image = None;
                }
                SstvEvent::ImageComplete {
                    image,
                    sync_quality,
                    ..
                } => {
                    result.mode = None;
                    if !sync_quality.looks_like_noise() {
                        serial = serial.saturating_add(1);
                        result.image = Some(Image {
                            serial,
                            mode: format!("{:?}", image.mode),
                            width: image.width,
                            height: image.height,
                            data: image.pixels.into_iter().flatten().collect(),
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(
        debug_assertions,
        ignore = "full 48 kHz picture decode; run with --release"
    )]
    fn robot36_roundtrips_and_playback_waits_for_key() {
        let rgb = vec![130; IMAGE_BYTES];
        let waveform = robot36(&rgb).unwrap();
        let mut playback = Playback::new(waveform);
        assert!(playback.block(false, false).iter().all(|s| *s == 0.));
        assert_eq!(playback.position, 0);
        let mut decoder = SstvDecoder::new(RATE).unwrap();
        let mut result = None;
        while !playback.finished() {
            for event in decoder.process(&playback.block(true, false)) {
                if let SstvEvent::ImageComplete {
                    image,
                    sync_quality,
                    ..
                } = event
                {
                    result = Some((image, sync_quality));
                }
            }
        }
        // Include receiver silence after the sender unkeys.
        for _ in 0..160 {
            for event in decoder.process(&playback.block(true, false)) {
                if let SstvEvent::ImageComplete {
                    image,
                    sync_quality,
                    ..
                } = event
                {
                    result = Some((image, sync_quality));
                }
            }
        }
        let (image, quality) = result.unwrap();
        assert_eq!(image.mode, slowrx::SstvMode::Robot36);
        assert_eq!((image.width, image.height), (320, 240));
        assert!(!quality.looks_like_noise());
        assert!(robot36(&rgb[..3]).is_none());
    }
}
