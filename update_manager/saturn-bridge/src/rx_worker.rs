//! Managed RX media consumers. Acquisition owns the publisher and the applied
//! stream boundary. Each worker owns its native/stateful processing and cursor.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::display_spectrum::LatestIqRing;
use crate::radio_model::RadioModel;
use crate::rx_continuity::{Cursor, History, BLOCK_PAIRS};
use crate::tci::{RxMediaStamp, TciFrontend};
use crate::wdsp::WdspRxEngine;
use crate::xdma_backend::DirectIqPacketizer;
use crate::xdma_telemetry::SharedRxPerformance;
use crate::xdma_tx_radio::DirectXdmaTxRadio;

const IDLE_WAIT: Duration = Duration::from_millis(2);
const LIVE_BACKLOG_BLOCKS: u64 = 32;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AudioControls {
    pub reset: u64,
    pub frame_samples: Option<usize>,
}

#[derive(Clone)]
pub(crate) struct Settings {
    pub epoch: u64,
    pub audio_epoch: u64,
    pub model: RadioModel,
    pub receiving: bool,
    pub audio: bool,
    pub headphones: bool,
    pub dsp: bool,
    pub raw_iq: bool,
    pub spectrum: bool,
    pub audio_controls: AudioControls,
}

impl Settings {
    fn same_configuration(&self, other: &Self) -> bool {
        self.epoch == other.epoch
            && self.audio_epoch == other.audio_epoch
            && self.receiving == other.receiving
            && self.model.desired == other.model.desired
            && self.audio == other.audio
            && self.headphones == other.headphones
            && self.dsp == other.dsp
            && self.raw_iq == other.raw_iq
            && self.spectrum == other.spectrum
            && self.audio_controls == other.audio_controls
    }
}

#[derive(Clone, Default)]
pub(crate) struct DspReport {
    pub epoch: u64,
    pub meter: Option<f32>,
    pub stereo: bool,
    pub nnr_slot: Option<i32>,
    pub performance: SharedRxPerformance,
}

#[derive(Default)]
struct CursorReport {
    read: AtomicU64,
    skipped: AtomicU64,
    publication_gaps: AtomicU64,
    published_position: AtomicU64,
    backlog_high_water: AtomicU64,
    age: Mutex<crate::xdma_telemetry::LatencyHistogram>,
}

impl CursorReport {
    fn observe(&self, cursor: &Cursor, age: Duration) {
        self.read.store(cursor.consumed, Ordering::Relaxed);
        self.skipped.store(cursor.skipped, Ordering::Relaxed);
        self.publication_gaps
            .store(cursor.publication_gaps, Ordering::Relaxed);
        self.published_position
            .store(cursor.published_position, Ordering::Relaxed);
        if let Ok(mut histogram) = self.age.try_lock() {
            histogram.record(age);
        }
    }

    fn json(&self, published: u64) -> String {
        let age = self.age.try_lock().ok().map(|age| age.cumulative_json());
        format!(
            "{{\"examined_pairs\":{},\"skipped_published_pairs\":{},\"publication_gap_pairs\":{},\"pending_published_pairs\":{},\"backlog_high_water_blocks\":{},\"age\":{}}}",
            self.read.load(Ordering::Relaxed),
            self.skipped.load(Ordering::Relaxed),
            self.publication_gaps.load(Ordering::Relaxed),
            published.saturating_sub(self.published_position.load(Ordering::Relaxed)),
            self.backlog_high_water.load(Ordering::Relaxed),
            age.as_deref().unwrap_or("null"),
        )
    }
}

struct Shared {
    stop: AtomicBool,
    epoch: Arc<AtomicU64>,
    audio_epoch: Arc<AtomicU64>,
    settings: Mutex<Settings>,
    version: AtomicU64,
    report: Mutex<DspReport>,
    failure: Mutex<Option<String>>,
    dsp_cursor: CursorReport,
    display_cursor: CursorReport,
}

impl Shared {
    fn stamp(&self, epoch: u64) -> RxMediaStamp {
        RxMediaStamp::new(self.epoch.clone(), epoch)
    }

    fn current(&self, epoch: u64) -> bool {
        epoch != 0 && self.epoch.load(Ordering::Acquire) == epoch
    }

    fn refresh(&self, version: &mut u64, local: &mut Settings) -> bool {
        let latest = self.version.load(Ordering::Acquire);
        if *version != latest {
            if let Ok(settings) = self.settings.try_lock() {
                *local = settings.clone();
                *version = self.version.load(Ordering::Acquire);
            }
        }
        *version == self.version.load(Ordering::Acquire)
    }

    fn fail(&self, error: String) {
        *self.failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(error);
        self.audio_epoch.store(0, Ordering::Release);
        self.epoch.store(0, Ordering::Release);
        self.stop.store(true, Ordering::Release);
    }
}

pub(crate) struct Workers {
    shared: Arc<Shared>,
    last_settings: Settings,
    notifications: u64,
    dsp: Option<JoinHandle<()>>,
    display: Option<JoinHandle<()>>,
}

impl Workers {
    pub(crate) fn spawn(
        initial: Settings,
        history: Arc<History>,
        front: Arc<TciFrontend>,
        spectrum_ring: Arc<LatestIqRing>,
        local_audio: Option<Arc<DirectXdmaTxRadio>>,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            epoch: Arc::new(AtomicU64::new(0)),
            audio_epoch: Arc::new(AtomicU64::new(0)),
            settings: Mutex::new(initial.clone()),
            version: AtomicU64::new(1),
            report: Mutex::new(DspReport::default()),
            failure: Mutex::new(None),
            dsp_cursor: CursorReport::default(),
            display_cursor: CursorReport::default(),
        });
        let mut workers = Self {
            shared: shared.clone(),
            last_settings: initial.clone(),
            notifications: 0,
            dsp: None,
            display: None,
        };
        let (started, ready) = mpsc::sync_channel(1);
        let dsp_shared = shared.clone();
        let dsp_settings = initial.clone();
        let dsp_history = history.clone();
        let dsp_front = front.clone();
        workers.dsp = Some(thread::Builder::new().name("saturn-rx-dsp".into()).spawn(
            move || {
                let engine = match WdspRxEngine::new(&dsp_settings.model) {
                    Ok(engine) => engine,
                    Err(error) => {
                        let _ = started.send(Err(error.to_string()));
                        return;
                    }
                };
                if started.send(Ok(())).is_ok() {
                    run_dsp(
                        engine,
                        &dsp_shared,
                        &dsp_history,
                        &dsp_front,
                        dsp_settings,
                        local_audio.as_deref(),
                    );
                }
            },
        )?);
        ready
            .recv()
            .map_err(std::io::Error::other)?
            .map_err(std::io::Error::other)?;
        workers.display = Some(
            thread::Builder::new()
                .name("saturn-rx-display".into())
                .spawn(move || {
                    run_display(&shared, &history, &front, &spectrum_ring, initial);
                })?,
        );
        Ok(workers)
    }

    pub(crate) fn invalidate(&self) {
        self.shared.audio_epoch.store(0, Ordering::Release);
        self.invalidate_iq();
    }

    pub(crate) fn invalidate_iq(&self) {
        self.shared.epoch.store(0, Ordering::Release);
    }

    pub(crate) fn configure(&mut self, settings: Settings) -> bool {
        if self.shared.stop.load(Ordering::Acquire) {
            return false;
        }
        if !self.last_settings.same_configuration(&settings) {
            let Ok(mut pending) = self.shared.settings.try_lock() else {
                return false;
            };
            *pending = settings.clone();
            self.last_settings = settings;
            self.shared.version.fetch_add(1, Ordering::Release);
        }
        let epoch = if self.last_settings.receiving {
            self.last_settings.epoch
        } else {
            0
        };
        self.shared.epoch.store(epoch, Ordering::Release);
        let audio_epoch = if self.last_settings.receiving {
            self.last_settings.audio_epoch
        } else {
            0
        };
        self.shared
            .audio_epoch
            .store(audio_epoch, Ordering::Release);
        true
    }

    pub(crate) fn media_stamp(&self, epoch: u64) -> RxMediaStamp {
        self.shared.stamp(epoch)
    }

    pub(crate) fn wake(&mut self) {
        self.notifications = self.notifications.saturating_add(1);
        if let Some(handle) = &self.dsp {
            handle.thread().unpark();
        }
        if let Some(handle) = &self.display {
            handle.thread().unpark();
        }
    }

    pub(crate) fn report(&self) -> Option<DspReport> {
        self.shared.report.try_lock().ok().map(|r| r.clone())
    }

    pub(crate) fn failure(&self) -> Option<String> {
        self.shared
            .failure
            .try_lock()
            .ok()
            .and_then(|error| error.clone())
            .or_else(|| {
                [&self.dsp, &self.display]
                    .iter()
                    .any(|worker| worker.as_ref().is_some_and(|handle| handle.is_finished()))
                    .then(|| "managed RX worker stopped unexpectedly".into())
            })
    }

    pub(crate) fn telemetry(&self, history: &History) -> String {
        let counters = &history.counters;
        let read = |n: &AtomicU64| n.load(Ordering::Relaxed);
        let published = read(&counters.published);
        format!(
            "{{\"storage_bytes\":{},\"accepted_pairs\":{},\"published_pairs\":{},\"publication_dropped_pairs\":{},\"p2_missing_packets\":{},\"p2_old_packets\":{},\"source_discontinuities\":{},\"transition_excluded_pairs\":{},\"rx_disabled_pairs\":{},\"producer_max_ns\":{},\"worker_notification_batches\":{},\"dsp\":{},\"display\":{}}}",
            history.storage_bytes(), read(&counters.accepted), published,
            read(&counters.publication_drops), read(&counters.p2_missing_packets),
            read(&counters.p2_old_packets), read(&counters.source_discontinuities),
            read(&counters.transition_excluded), read(&counters.tx_excluded),
            read(&counters.write_max_ns), self.notifications, self.shared.dsp_cursor.json(published), self.shared.display_cursor.json(published),
        )
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.invalidate();
        self.shared.stop.store(true, Ordering::Release);
        self.wake();
        for worker in [&mut self.dsp, &mut self.display] {
            if let Some(worker) = worker.take() {
                let _ = worker.join();
            }
        }
    }
}

fn run_dsp(
    mut engine: WdspRxEngine,
    shared: &Shared,
    history: &History,
    front: &TciFrontend,
    mut settings: Settings,
    local_audio: Option<&DirectXdmaTxRadio>,
) {
    let mut version = 0;
    let mut cursor = Cursor::default();
    let mut scratch = [0.0; BLOCK_PAIRS * 2];
    let mut applied_audio_epoch = 0;
    let mut audio_controls = AudioControls::default();
    let mut report_due = Instant::now();
    let mut applied_version = 0;
    while !shared.stop.load(Ordering::Acquire) {
        #[cfg(test)]
        {
            let pause_ms = history.test_pause_dsp_ms.swap(0, Ordering::AcqRel);
            if pause_ms != 0 {
                history.test_dsp_paused.store(true, Ordering::Release);
                thread::sleep(Duration::from_millis(pause_ms));
                history.test_dsp_paused.store(false, Ordering::Release);
            }
        }
        if !shared.refresh(&mut version, &mut settings) {
            thread::park_timeout(IDLE_WAIT);
            continue;
        }
        let new_audio_epoch = applied_audio_epoch != settings.audio_epoch;
        if applied_version != version || new_audio_epoch {
            let start = history.audio_trace.as_ref().map(|_| Instant::now());
            if new_audio_epoch || !settings.dsp || !settings.receiving {
                engine.suspend_for_tx();
            }
            if let Err(error) = engine.sync_model(&settings.model) {
                shared.fail(error.to_string());
                break;
            }
            engine.set_audio_output_enabled(settings.audio || settings.headphones);
            if settings.audio_controls.reset != audio_controls.reset {
                engine.reset_audio_packetizer();
            }
            if settings.audio_controls.frame_samples != audio_controls.frame_samples {
                if let Some(samples) = settings.audio_controls.frame_samples {
                    engine.set_audio_frame_float_count(samples);
                }
            }
            audio_controls = settings.audio_controls;
            applied_audio_epoch = settings.audio_epoch;
            applied_version = version;
            if let (Some(trace), Some(start)) = (&history.audio_trace, start) {
                trace.record(
                    "dsp_config",
                    Instant::now(),
                    start.elapsed(),
                    settings.epoch,
                    cursor.position,
                    version,
                    false,
                );
            }
        }
        let backlog = cursor.backlog(history);
        shared
            .dsp_cursor
            .backlog_high_water
            .fetch_max(backlog, Ordering::Relaxed);
        if backlog > LIVE_BACKLOG_BLOCKS {
            cursor.jump_to_recent(history, 1);
        }
        let skipped_before = cursor.skipped;
        let Some((frame, skipped)) = cursor.next(history, &mut scratch) else {
            let parked = history.audio_trace.as_ref().map(|_| Instant::now());
            thread::park_timeout(IDLE_WAIT);
            if let (Some(trace), Some(parked)) = (&history.audio_trace, parked) {
                trace.record(
                    "dsp_wake",
                    Instant::now(),
                    parked.elapsed(),
                    settings.epoch,
                    cursor.position,
                    cursor.backlog(history),
                    false,
                );
            }
            continue;
        };
        shared
            .dsp_cursor
            .observe(&cursor, frame.input.observed.elapsed());
        if !settings.dsp
            || !settings.receiving
            || frame.input.stream.epoch != settings.epoch
            || !shared.current(settings.epoch)
        {
            continue;
        }
        let mut stamp = RxMediaStamp::new(shared.audio_epoch.clone(), settings.audio_epoch);
        if let Some(trace) = &history.audio_trace {
            stamp = stamp.with_timing(crate::rx_audio_trace::Anchor {
                trace: trace.clone(),
                iq_position: frame.first_pair,
                stream_epoch: frame.input.stream.epoch,
            });
            stamp.trace("dsp_read", frame.input.observed.elapsed(), backlog, false);
        }
        if skipped || frame.input.gap.is_some() {
            front.break_pcm_continuity();
            let lost = cursor.skipped - skipped_before;
            let start = history.audio_trace.as_ref().map(|_| Instant::now());
            if skipped {
                stamp.trace("dsp_skip", Duration::ZERO, lost, lost != 0);
            }
            engine.suspend_for_tx();
            engine.resume_from_tx();
            if let Some(start) = start {
                stamp.trace("dsp_gap_reset", start.elapsed(), lost, false);
            }
        } else {
            // A hard epoch remains stopped until this first current IQ block.
            engine.resume_from_tx();
        }
        let rate = engine.audio_sample_rate_hz();
        let volume = settings.model.desired.rx_volume_db;
        let start = history.audio_trace.as_ref().map(|_| Instant::now());
        engine.process_iq_observed(
            &scratch[..frame.pairs * 2],
            |samples| {
                if !stamp.current() {
                    return;
                }
                stamp.trace(
                    "pcm_produced",
                    Duration::ZERO,
                    (samples.len() / 2) as u64,
                    false,
                );
                if settings.headphones && rate == 48_000 {
                    if let Some(radio) = local_audio {
                        radio.push_rx_headphone_audio(samples, volume);
                    }
                }
                front.publish_rx_audio_frame(rate, samples, volume, Some(stamp.clone()));
            },
            |elapsed| {
                stamp.trace("wdsp_exchange", elapsed, 0, false);
                #[cfg(test)]
                {
                    let delay_ms = history.test_exchange_delay_ms.load(Ordering::Acquire);
                    if delay_ms != 0 {
                        let start = Instant::now();
                        thread::sleep(Duration::from_millis(delay_ms));
                        stamp.trace("injected_exchange_delay", start.elapsed(), delay_ms, false);
                    }
                }
            },
        );
        if let Some(start) = start {
            stamp.trace("dsp_process", start.elapsed(), frame.pairs as u64, false);
        }
        if Instant::now() >= report_due && shared.current(settings.epoch) {
            if let Ok(mut report) = shared.report.try_lock() {
                *report = DspReport {
                    epoch: settings.epoch,
                    meter: engine.smeter_dbm(),
                    stereo: engine.wbfm_stereo_detected(),
                    nnr_slot: engine.nnr_model_slot(),
                    performance: engine.performance().clone(),
                };
            }
            report_due = Instant::now() + Duration::from_millis(20);
        }
    }
}

fn run_display(
    shared: &Shared,
    history: &History,
    front: &TciFrontend,
    spectrum: &LatestIqRing,
    mut settings: Settings,
) {
    let mut version = 0;
    let mut cursor = Cursor::default();
    let mut scratch = [0.0; BLOCK_PAIRS * 2];
    let mut rate = u32::from(settings.model.desired.ddc0_sample_rate_khz) * 1000;
    let mut packetizer = DirectIqPacketizer::for_rate(rate);
    let mut active_scope = None;
    while !shared.stop.load(Ordering::Acquire) {
        if !shared.refresh(&mut version, &mut settings) {
            thread::park_timeout(IDLE_WAIT);
            continue;
        }
        let scope = (
            settings.epoch,
            settings.spectrum,
            settings.raw_iq,
            settings.receiving,
        );
        if active_scope != Some(scope) {
            packetizer.reset();
            spectrum.restart_rx(
                u64::from(settings.model.desired.iq_center_hz),
                shared.stamp(settings.epoch),
            );
            active_scope = Some(scope);
        }
        let backlog = cursor.backlog(history);
        shared
            .display_cursor
            .backlog_high_water
            .fetch_max(backlog, Ordering::Relaxed);
        if backlog > LIVE_BACKLOG_BLOCKS {
            cursor.jump_to_recent(history, 1);
        }
        let Some((frame, skipped)) = cursor.next(history, &mut scratch) else {
            thread::park_timeout(IDLE_WAIT);
            continue;
        };
        shared
            .display_cursor
            .observe(&cursor, frame.input.observed.elapsed());
        if !settings.receiving
            || frame.input.stream.epoch != settings.epoch
            || !shared.current(settings.epoch)
        {
            continue;
        }
        if rate != frame.input.stream.rate_hz {
            rate = frame.input.stream.rate_hz;
            packetizer = DirectIqPacketizer::for_rate(rate);
        }
        if skipped || frame.input.boundary || frame.input.gap.is_some() {
            packetizer.reset();
            spectrum.restart_rx(
                u64::from(frame.input.stream.center_hz),
                shared.stamp(settings.epoch),
            );
        }
        let iq = &scratch[..frame.pairs * 2];
        if settings.spectrum {
            spectrum.push(iq);
        }
        if settings.raw_iq {
            let stamp = shared.stamp(settings.epoch);
            packetizer.push(iq, |frame| {
                front.publish_rx_full_rate_iq_frame(rate, frame, Some(stamp.clone()));
            });
        }
    }
}
