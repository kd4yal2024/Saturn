use std::borrow::Cow;
use std::collections::VecDeque;
use std::env;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::p2::session::P2Session;
use crate::radio_model::{PureSignalState, RadioModel, TxPhase};
use crate::sync_ext::MutexExt;
use crate::tx_audio::{TxAudioIngressStats, TxAudioMessage, TxAudioSource};
use crate::wdsp::{
    MicRateMatcher, MicRmatchDiags, WdspTxEngine, DUC_IQ_SAMPLES_PER_PACKET,
    TX_MIC_SAMPLES_PER_DSP_BLOCK, WDSP_TX_IQ_RATE_HZ,
};
use crate::xdma::XdmaError;
use crate::xdma_duc::{
    allowed_cpu_ids, current_scheduler, enable_realtime_fifo, pin_current_thread,
};

#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) mod feedback_owner;
#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) mod feedback_stream;
#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) mod owner_mailbox;
pub(crate) mod owner_selection;
#[cfg(feature = "managed-puresignal")]
pub(crate) mod production_owner;
#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) mod ps_ingress;
#[cfg(feature = "offline-puresignal-owner-adapters")]
mod sstv;
#[cfg(feature = "offline-puresignal-owner-adapters")]
mod freedv;
#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) mod ps_measurement;
#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) mod ps_media;
#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) mod ps_owner_loop;
#[cfg(feature = "offline-puresignal-owner-adapters")]
pub(crate) mod ps_owner_queue;
#[cfg(feature = "offline-puresignal-owner-adapters")]
mod satp_provenance;
mod scheduler;

const TX_SILENCE_GAP: Duration = Duration::from_millis(250);
const TX_KEEPALIVE_RESUME_FRAMES: u8 = 3;
const TX_UNKEY_BURST_COUNT: usize = 12;
const TX_UNKEY_BURST_SPACING: Duration = Duration::from_millis(5);
const TX_KEY_IQ_PEAK_THRESHOLD: f32 = 0.001;
/// Minimum mic input peak (linear) to consider as real operator audio.
/// Below this, mic frames are treated as silence/noise regardless of what
/// WDSP outputs (which can include residual filter state).
pub(crate) const TX_KEY_MIC_PEAK_THRESHOLD: f32 = 0.005;
/// Maximum age of the last keyable mic frame for the mic gate to be open.
/// If the operator stops speaking, the gate closes after this window,
/// preventing stale mic detection from allowing RF keying on WDSP residuals.
const TX_MIC_RECENCY_WINDOW: Duration = Duration::from_millis(500);
// One contiguous 20 ms window (3840 complex samples) for each display frame.
// The frontend rate-limits snapshots; the browser must not concatenate gaps.
const TX_DISPLAY_DUC_PACKETS_PER_FRAME: usize = 16;
const TX_ZERO_IQ_LOG_INTERVAL: Duration = Duration::from_millis(500);
const DEFAULT_TX_WATCHDOG: Duration = Duration::from_secs(180);
const MIN_TX_WATCHDOG: Duration = Duration::from_secs(3);
const MAX_TX_WATCHDOG: Duration = Duration::from_secs(180);

// Phase 0B B1 watchdog (d) — TX source stall: bound on real mic-frame
// *arrival* (not audio level) while armed/keyed. Keepalive zero-fill bridges
// silence but must never substitute for a live source (B1 spec §2.3, INV-4).
const DEFAULT_TX_SOURCE_STALL: Duration = Duration::from_millis(2000);
const MIN_TX_SOURCE_STALL: Duration = Duration::from_millis(500);
const MAX_TX_SOURCE_STALL: Duration = Duration::from_millis(10_000);
const MAX_DUC_PACKETS_PER_LOOP: usize = 8;
const MAX_TX_COMMANDS_PER_LOOP: usize = 128;
const MAX_TX_AUDIO_MESSAGES_PER_LOOP: usize = 128;
const DEFAULT_TX_MIC_PREFILL_SAMPLES: usize = 2_048;
const MIN_TX_MIC_PREFILL_MS: u64 = 20;
const MAX_TX_MIC_PREFILL_MS: u64 = 250;
const TX_ACTIVE_IDLE_SLEEP: Duration = Duration::from_micros(250);
const PURE_SIGNAL_FEEDBACK_TIMEOUT: Duration = Duration::from_millis(250);
const PURE_SIGNAL_STATUS_PERIOD: Duration = Duration::from_millis(100);

pub type TxRadioResult = Result<(), String>;

/// Hardware-output boundary for the shared WDSP/TCI transmit state machine.
///
/// P2 remains the default implementation. The direct-XDMA implementation uses
/// the same arm, mic/IQ, watchdog, unkey, and diagnostics logic while changing
/// only how radio configuration and DUC IQ reach the FPGA.
pub trait TxRadio: Send + Sync {
    fn signal_capture(&self) -> Option<crate::tx_signal_capture::Producer> {
        None
    }
    /// Optional local headphone monitor. Implementations must never block TX.
    fn monitor_iq(&self, _iq: &[f32], _mode: crate::radio_model::DemodMode) {}
    fn stop_monitor(&self) {}
    fn configure_puresignal_feedback(&self) -> TxRadioResult;
    fn send_duc_specific(&self, model: &RadioModel) -> TxRadioResult;
    fn send_high_priority(&self, model: &RadioModel) -> TxRadioResult;
    /// Stage the first keyable DUC IQ and key the selected backend when its
    /// transmit data plane is ready. Direct XDMA may return `Ok(false)` while
    /// it accumulates a safe FIFO prefill; P2 keys and sends immediately.
    fn try_key_with_iq(&self, model: &RadioModel, iq_samples: &[f32]) -> Result<bool, String>;
    fn send_duc_iq(&self, iq_samples: &[f32]) -> TxRadioResult;
    /// Maximum number of consecutive DUC IQ packets that the backend can
    /// accept in one output operation. P2 preserves its established
    /// packet-at-a-time UDP cadence; direct XDMA advertises a bounded batch so
    /// one kernel wakeup can replenish several milliseconds of FPGA FIFO.
    fn max_duc_iq_batch_packets(&self) -> usize {
        1
    }
    /// Send consecutive, distinct DUC IQ packets in chronological order.
    /// Backends without a native batching primitive retain packet-at-a-time
    /// behavior through this default implementation.
    fn send_duc_iq_batch(&self, iq_samples: &[f32]) -> TxRadioResult {
        let floats_per_packet = DUC_IQ_SAMPLES_PER_PACKET * 2;
        if iq_samples.is_empty() || !iq_samples.len().is_multiple_of(floats_per_packet) {
            return Err(format!(
                "invalid DUC IQ batch: floats={} packet_floats={floats_per_packet}",
                iq_samples.len()
            ));
        }
        for packet in iq_samples.chunks_exact(floats_per_packet) {
            self.send_duc_iq(packet)?;
        }
        Ok(())
    }
    /// Exercise the DUC data path while RF controls remain forced to receive.
    /// P2 uses only the browser-side diagnostic; direct XDMA also validates
    /// packing, DMA writes, FIFO pacing, and cleanup in this mode.
    fn stage_iq_rf_disabled(&self, _model: &RadioModel, _iq_samples: &[f32]) -> TxRadioResult {
        Ok(())
    }
    /// Batch counterpart to `stage_iq_rf_disabled`. The default preserves the
    /// one-packet staging contract for non-XDMA backends.
    fn stage_iq_batch_rf_disabled(&self, model: &RadioModel, iq_samples: &[f32]) -> TxRadioResult {
        let floats_per_packet = DUC_IQ_SAMPLES_PER_PACKET * 2;
        if iq_samples.is_empty() || !iq_samples.len().is_multiple_of(floats_per_packet) {
            return Err(format!(
                "invalid RF-disabled DUC IQ batch: floats={} packet_floats={floats_per_packet}",
                iq_samples.len()
            ));
        }
        for packet in iq_samples.chunks_exact(floats_per_packet) {
            self.stage_iq_rf_disabled(model, packet)?;
        }
        Ok(())
    }
    /// Number of zero-input WDSP blocks to process and discard whenever TX is
    /// armed. Direct hardware uses this to flush retained native filter state;
    /// P2 keeps its established zero-latency behavior.
    fn startup_settle_blocks(&self) -> usize {
        0
    }
    /// Consecutive mic-qualified IQ packets required before RF may be keyed.
    /// A backend may raise this above one to reject startup transients.
    fn key_qualification_packets(&self) -> usize {
        1
    }
    /// How recently a keyable mic block must have entered WDSP for its output
    /// IQ to qualify. Direct hardware narrows this alignment window.
    fn keyable_mic_window(&self) -> Duration {
        TX_MIC_RECENCY_WINDOW
    }
    /// Direct hardware aligns mic qualification to the fixed block entering
    /// WDSP. P2 retains its established browser-frame qualification point.
    fn qualify_mic_at_dsp_input(&self) -> bool {
        false
    }
    /// Recreate the native WDSP channel for each arm. Direct XDMA uses this to
    /// prevent filter/ALC state from one transmission entering the next one.
    fn recreate_wdsp_on_arm(&self) -> bool {
        false
    }
    /// Direct XDMA cannot tolerate a synchronous WDSP reconfiguration while
    /// its hardware FIFO is draining. Such changes take effect on next arm.
    fn defer_model_changes_while_keyed(&self) -> bool {
        false
    }
    /// Direct FPGA output must not depend on ordinary time-sharing latency.
    /// P2 uses its established UDP producer and leaves this unset.
    fn realtime_priority(&self) -> Option<i32> {
        None
    }
    fn configure_rx_ddc(
        &self,
        ddc_index: u8,
        sample_rate_khz: u16,
        sample_size_bits: u8,
        adc: u8,
    ) -> TxRadioResult;
}

impl TxRadio for P2Session {
    fn configure_puresignal_feedback(&self) -> TxRadioResult {
        P2Session::configure_puresignal_feedback(self).map_err(|error| error.to_string())
    }

    fn send_duc_specific(&self, model: &RadioModel) -> TxRadioResult {
        P2Session::send_duc_specific(self, model).map_err(|error| error.to_string())
    }

    fn send_high_priority(&self, model: &RadioModel) -> TxRadioResult {
        P2Session::send_high_priority(self, model).map_err(|error| error.to_string())
    }

    fn try_key_with_iq(&self, model: &RadioModel, iq_samples: &[f32]) -> Result<bool, String> {
        P2Session::send_high_priority(self, model).map_err(|error| error.to_string())?;
        P2Session::send_duc_iq(self, iq_samples).map_err(|error| error.to_string())?;
        Ok(true)
    }

    fn send_duc_iq(&self, iq_samples: &[f32]) -> TxRadioResult {
        P2Session::send_duc_iq(self, iq_samples).map_err(|error| error.to_string())
    }

    fn configure_rx_ddc(
        &self,
        ddc_index: u8,
        sample_rate_khz: u16,
        sample_size_bits: u8,
        adc: u8,
    ) -> TxRadioResult {
        P2Session::configure_rx_ddc(self, ddc_index, sample_rate_khz, sample_size_bits, adc)
            .map_err(|error| error.to_string())
    }
}

fn duc_iq_packet_period() -> Duration {
    Duration::from_secs_f64(DUC_IQ_SAMPLES_PER_PACKET as f64 / WDSP_TX_IQ_RATE_HZ as f64)
}

fn duc_batch_packet_count(
    batching_allowed: bool,
    available_packets: usize,
    backend_limit: usize,
    loop_limit: usize,
) -> usize {
    let state_limit = if batching_allowed {
        backend_limit.max(1)
    } else {
        1
    };
    available_packets.min(state_limit).min(loop_limit)
}

fn duc_iq_packet_can_key_rf(rf_enabled: bool, peak: f32) -> bool {
    rf_enabled && peak >= TX_KEY_IQ_PEAK_THRESHOLD
}

/// Compound RF keying predicate. Requires:
///  1. RF is enabled and IQ peak exceeds threshold
///  2. Recent mic audio above noise floor (or two-tone mode)
pub(crate) fn can_key_rf(rf_enabled: bool, iq_peak: f32, mic_recent: bool, two_tone: bool) -> bool {
    duc_iq_packet_can_key_rf(rf_enabled, iq_peak) && (mic_recent || two_tone)
}

/// AM/SAM intentionally carry RF during silence. An authorized arm still
/// requires a live input source and nonzero native IQ; zero-fill alone must
/// not manufacture source liveness. SSB/DSB retain speech-level qualification.
pub(crate) fn key_source_qualified(
    mode: crate::radio_model::DemodMode,
    voiced_recent: bool,
    source_recent: bool,
) -> bool {
    voiced_recent
        || (matches!(
            mode,
            crate::radio_model::DemodMode::Am | crate::radio_model::DemodMode::Sam
        ) && source_recent)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct KeyQualification {
    required: usize,
    consecutive: usize,
}

impl KeyQualification {
    pub(crate) fn new(required: usize) -> Self {
        Self {
            required: required.max(1),
            consecutive: 0,
        }
    }

    fn reset(&mut self) {
        self.consecutive = 0;
    }

    pub(crate) fn observe(&mut self, eligible: bool) -> bool {
        if eligible {
            self.consecutive = self.consecutive.saturating_add(1).min(self.required);
        } else {
            self.reset();
        }
        self.consecutive >= self.required
    }
}

fn settle_wdsp_tx(wdsp_tx: &mut WdspTxEngine, blocks: usize) {
    if blocks == 0 {
        return;
    }
    let silence = vec![0.0; TX_MIC_SAMPLES_PER_DSP_BLOCK];
    for _ in 0..blocks {
        wdsp_tx.push_mic(&silence);
    }
    wdsp_tx.pending_iq.clear();
}

pub enum TxCommand {
    SelectAudioSource(TxAudioSource),
    /// PTT pressed — arm WDSP TX channel, wait for DUC IQ before keying.
    Arm {
        rf_enabled: bool,
    },
    /// Non-default owner-integration envelope. Issued before queuing, never
    /// reconstructed from a legacy Arm boolean when the consumer dequeues it.
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    #[allow(dead_code)] // no live producer selects the review-only envelope
    PureSignalAuthorizedArm(ps_owner_queue::AuthorizedArm),
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    MeasurementOnly(ps_owner_queue::AuthorizedMeasurement),
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    #[allow(dead_code)] // stamped configuration; no live producer selects it
    PureSignalOwnerConfig(Box<ps_owner_loop::Configuration>),
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    PureSignalFaultAck(ps_ingress::FaultAck),
    /// PTT released — unkey, send stop burst, deactivate WDSP.
    Disarm,
    PureSignalFeedback {
        sequence: u32,
        tx_reference: Vec<f64>,
        rx_feedback: Vec<f64>,
        received_at: Instant,
    },
    PureSignalReset,
    /// TX-relevant model parameters changed — re-sync WDSP TX DSP chain.
    ModelChanged,
    /// Shut down the TX thread.
    Shutdown,
}

pub enum TxEvent {
    /// Radio keyed (MOX asserted, DUC IQ flowing).
    Keyed,
    /// Radio unkeyed (MOX de-asserted).
    Unkeyed,
    /// TX DUC IQ display frame for the browser panadapter/waterfall.
    TxIqFrame {
        sample_rate_hz: u32,
        iq_samples: Vec<f32>,
    },
    /// Compact TX timing/level diagnostics for bridge status logging.
    Diagnostics(TxDiagnostics),
    PureSignalStatus(PureSignalStatus),
}

#[derive(Clone, Copy, Debug)]
pub struct PureSignalStatus {
    pub state: PureSignalState,
    pub feedback_level: i32,
    pub calibration_count: i32,
    pub correcting: bool,
    pub max_tx: f64,
    pub feedback_packets: u64,
    pub feedback_gaps: u64,
    pub attenuation_db: u8,
}

#[derive(Clone, Debug)]
pub struct TxDiagnostics {
    pub state: &'static str,
    pub rf_enabled: bool,
    pub mic_frames: u64,
    pub duc_packets: u64,
    pub armed_ms: u64,
    pub first_mic_ms: Option<u64>,
    pub first_iq_ms: Option<u64>,
    pub first_keyable_iq_ms: Option<u64>,
    pub mic_recent: bool,
    pub keyed_ms: Option<u64>,
    pub input_peak: f32,
    pub output_peak: f32,
    pub mic_peak_db: f64,
    pub comp_peak_db: f64,
    pub comp_avg_db: f64,
    pub alc_peak_db: f64,
    pub alc_avg_db: f64,
    pub alc_gain_db: f64,
    pub out_peak_db: f64,
    pub total_input_samples: u64,
    pub total_output_pairs: u64,
    pub pending_mic_floats: usize,
    pub pending_iq_floats: usize,
    pub mic_rmatch_enabled: bool,
    pub mic_rmatch_underflows: i32,
    pub mic_rmatch_overflows: i32,
    pub mic_rmatch_var_ratio: f64,
    pub mic_rmatch_ringsize: i32,
    pub mic_rmatch_nring: i32,
    pub audio_source: &'static str,
    pub audio_ingress_depth: usize,
    pub audio_ingress_high_water: usize,
    pub satp_frames_enqueued: u64,
    pub satp_samples_enqueued: u64,
    pub satp_frames_queue_full: u64,
    pub satp_samples_queue_full: u64,
    pub satp_frames_accepted: u64,
    pub satp_samples_accepted: u64,
    pub satp_frames_rejected_idle: u64,
    pub satp_frames_rejected_source: u64,
    pub tci_frames_enqueued: u64,
    pub tci_samples_enqueued: u64,
    pub tci_frames_queue_full: u64,
    pub tci_samples_queue_full: u64,
    pub tci_frames_accepted: u64,
    pub tci_samples_accepted: u64,
    pub tci_frames_rejected_idle: u64,
    pub tci_frames_rejected_source: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxState {
    Idle,
    Armed,
    Keyed,
}

impl TxState {
    fn as_str(self) -> &'static str {
        match self {
            TxState::Idle => "idle",
            TxState::Armed => "armed",
            TxState::Keyed => "keyed",
        }
    }
}

fn should_defer_model_change(state: TxState, backend_requires_deferral: bool) -> bool {
    backend_requires_deferral && state == TxState::Keyed
}

pub fn spawn(
    session: Arc<dyn TxRadio>,
    radio_model: Arc<Mutex<RadioModel>>,
    cmd_rx: Receiver<TxCommand>,
    audio_rx: Receiver<TxAudioMessage>,
    audio_stats: Arc<TxAudioIngressStats>,
    audio_source: TxAudioSource,
    event_tx: Sender<TxEvent>,
    stop_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, XdmaError> {
    owner_selection::select(
        owner_selection::Selection::default(),
        || {
            spawn_legacy(
                session,
                radio_model,
                cmd_rx,
                audio_rx,
                audio_stats,
                audio_source,
                event_tx,
                stop_flag,
            )
        },
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        || {
            Err(XdmaError::Incompatible(
                "shared TX requires reviewed native/feedback admission; no runtime opt-in".into(),
            ))
        },
    )
}

fn spawn_legacy(
    session: Arc<dyn TxRadio>,
    radio_model: Arc<Mutex<RadioModel>>,
    cmd_rx: Receiver<TxCommand>,
    audio_rx: Receiver<TxAudioMessage>,
    audio_stats: Arc<TxAudioIngressStats>,
    audio_source: TxAudioSource,
    event_tx: Sender<TxEvent>,
    stop_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, XdmaError> {
    let realtime_priority = session.realtime_priority();
    let thread_stop = stop_flag.clone();
    let (startup_tx, startup_rx) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("saturn-tx".into())
        .spawn(move || {
            let scheduling = configure_tx_thread_scheduling(realtime_priority);
            match scheduling {
                Ok(Some((cpu, policy, priority))) => {
                    let _ = startup_tx.send(Ok(()));
                    println!(
                        "saturn-bridge: TX thread scheduling cpu={cpu} policy={policy} priority={priority}"
                    );
                    run(
                        session,
                        radio_model,
                        cmd_rx,
                        audio_rx,
                        audio_stats,
                        audio_source,
                        event_tx,
                        thread_stop,
                    );
                }
                Ok(None) => {
                    let _ = startup_tx.send(Ok(()));
                    run(
                        session,
                        radio_model,
                        cmd_rx,
                        audio_rx,
                        audio_stats,
                        audio_source,
                        event_tx,
                        thread_stop,
                    );
                }
                Err(error) => {
                    let message = error.to_string();
                    let _ = startup_tx.send(Err(message.clone()));
                    eprintln!("saturn-bridge: TX thread scheduling failed: {message}");
                }
            }
        })
        .map_err(|source| XdmaError::Io {
            action: "could not spawn Saturn TX thread",
            source,
        })?;

    match startup_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(())) => Ok(worker),
        Ok(Err(message)) => {
            let _ = worker.join();
            Err(XdmaError::Incompatible(message))
        }
        Err(RecvTimeoutError::Timeout) => {
            stop_flag.store(true, Ordering::SeqCst);
            let _ = worker.join();
            Err(XdmaError::Incompatible(
                "timed out configuring Saturn TX thread scheduling".into(),
            ))
        }
        Err(RecvTimeoutError::Disconnected) => {
            let _ = worker.join();
            Err(XdmaError::Incompatible(
                "Saturn TX thread exited before reporting scheduling readiness".into(),
            ))
        }
    }
}

fn configure_tx_thread_scheduling(
    realtime_priority: Option<i32>,
) -> Result<Option<(usize, &'static str, i32)>, XdmaError> {
    let Some(realtime_priority) = realtime_priority else {
        return Ok(None);
    };
    let cpu = allowed_cpu_ids()?
        .last()
        .copied()
        .ok_or_else(|| XdmaError::Incompatible("no CPU is available for direct XDMA TX".into()))?;
    pin_current_thread(cpu)?;
    enable_realtime_fifo(realtime_priority)?;
    let (policy, actual_priority) = current_scheduler()?;
    if policy != "fifo" || actual_priority != realtime_priority {
        return Err(XdmaError::Incompatible(format!(
            "direct XDMA TX scheduler verification failed: policy={policy} priority={actual_priority} expected=fifo/{realtime_priority}"
        )));
    }
    Ok(Some((cpu, policy, actual_priority)))
}

/// Most commands the worker holds aside at once. It also bounds the work of
/// one cancellation check, which scans the held commands and moves at most
/// enough more from the channel to fill this.
const MAX_TX_PENDING_COMMANDS: usize = 2 * MAX_TX_COMMANDS_PER_LOOP;

/// Next TX command: those already moved aside by `cancellation_check`, oldest
/// first, then whatever is still in the channel.
fn next_tx_command(
    pending: &mut VecDeque<TxCommand>,
    rx: &Receiver<TxCommand>,
) -> Result<TxCommand, TryRecvError> {
    match pending.pop_front() {
        Some(command) => Ok(command),
        None => rx.try_recv(),
    }
}

fn is_cancelling(command: &TxCommand) -> bool {
    matches!(command, TxCommand::Disarm | TxCommand::Shutdown)
}

/// What a cancellation check could establish about the commands behind the
/// arm that is about to key.
#[derive(Debug, PartialEq, Eq)]
enum CancellationCheck {
    /// Every queued command was inspected and none cancels the arm.
    Clear,
    /// A release, a shutdown or a closed channel is queued.
    Cancelled,
    /// More commands are queued than one check may inspect, so a release
    /// behind them cannot be ruled out. Keying must wait.
    Undetermined,
}

/// Looks for a release among the commands already queued, without reading
/// past a bounded number of them. Commands moved out of the channel are kept,
/// in order, and are consumed first by the next batch. The check stops at the
/// first release. If the backlog is deeper than `MAX_TX_PENDING_COMMANDS` it
/// reports `Undetermined` rather than assuming the unseen part is clear.
///
/// The command batch can stop right after an Arm, and an Arm's native setup or
/// the key preparation can take long enough for the release to arrive behind
/// it, so the release may still be unread when the keying code runs.
fn cancellation_check(
    pending: &mut VecDeque<TxCommand>,
    rx: &Receiver<TxCommand>,
) -> CancellationCheck {
    if pending.iter().any(is_cancelling) {
        return CancellationCheck::Cancelled;
    }
    while pending.len() < MAX_TX_PENDING_COMMANDS {
        match rx.try_recv() {
            Ok(command) => {
                let cancelling = is_cancelling(&command);
                pending.push_back(command);
                if cancelling {
                    return CancellationCheck::Cancelled;
                }
            }
            Err(TryRecvError::Empty) => return CancellationCheck::Clear,
            Err(TryRecvError::Disconnected) => return CancellationCheck::Cancelled,
        }
    }
    CancellationCheck::Undetermined
}

pub(crate) fn run(
    session: Arc<dyn TxRadio>,
    radio_model: Arc<Mutex<RadioModel>>,
    cmd_rx: Receiver<TxCommand>,
    audio_rx: Receiver<TxAudioMessage>,
    audio_stats: Arc<TxAudioIngressStats>,
    audio_source: TxAudioSource,
    event_tx: Sender<TxEvent>,
    stop_flag: Arc<AtomicBool>,
) {
    let mut wdsp_tx = {
        let model = radio_model.lock_unpoisoned();
        WdspTxEngine::new(&model)
    };
    let capture = session.signal_capture();
    wdsp_tx.set_signal_capture(capture.clone());
    #[cfg(feature = "managed-puresignal")]
    let mut correction_poll = crate::correction_monitor::Poller::new();

    let mic_block_period = Duration::from_secs_f64(TX_MIC_SAMPLES_PER_DSP_BLOCK as f64 / 48_000.0);
    let duc_packet_period = duc_iq_packet_period();
    let floats_per_packet = DUC_IQ_SAMPLES_PER_PACKET * 2;
    let tx_display_frame_floats = floats_per_packet * TX_DISPLAY_DUC_PACKETS_PER_FRAME;

    let mut state = TxState::Idle;
    let mut rf_enabled = false;
    let mut two_tone = false;
    let mut last_mic_audio_at = Instant::now();
    let mut mic_accept_after = Instant::now();
    let mut stale_mic_frames = 0u64;
    let mut backlog_dropped_samples = 0usize;
    let mut next_mic_dsp_at = Instant::now();
    let mut next_duc_iq_at = Instant::now();
    let mut pending_mic_samples: VecDeque<f32> = VecDeque::new();
    let mut mic_queue_underruns = 0u64;
    let mut mic_output_started = false;
    let mut last_mic_output_sample = 0.0f32;
    let mut keepalive_active = false;
    let mut keepalive_resume_frames = 0u8;
    let mut tx_armed_at = Instant::now();
    let mut last_zero_iq_log_at = Instant::now();
    let mut mic_frame_count = 0u64;
    let mut duc_packet_count = 0u64;
    let mut tx_display_buffer = Vec::with_capacity(tx_display_frame_floats);
    let mut tx_display_peak = 0.0f32;
    let mut last_diag_at = Instant::now();
    let mut last_diag_event_at = Instant::now();
    let mut first_mic_audio_at: Option<Instant> = None;
    let mut first_iq_at: Option<Instant> = None;
    let mut first_keyable_iq_at: Option<Instant> = None;
    let mut keyed_at: Option<Instant> = None;
    let mut last_keyable_mic_at: Option<Instant> = None;
    let mut pure_signal_last_sequence: Option<u32> = None;
    let mut pure_signal_last_feedback_at: Option<Instant> = None;
    let mut pure_signal_feedback_packets = 0u64;
    let mut pure_signal_feedback_gaps = 0u64;
    let mut pure_signal_last_calibration_count = 0i32;
    let mut pure_signal_fault_active = false;
    let mut pure_signal_last_status_at = Instant::now();
    let tx_watchdog = tx_watchdog_duration();
    let tx_source_stall_limit = tx_source_stall_limit();
    let mut tx_source_stall_count = 0u64;
    let tx_mic_prefill_samples = tx_mic_prefill_samples();
    let mic_queue_limit = mic_input_queue_limit(tx_mic_prefill_samples);
    let mic_max_age = Duration::from_secs_f64(mic_queue_limit as f64 / 48_000.0);
    let tx_mic_prefill_ms = tx_mic_prefill_samples as f64 / 48.0;
    // SATP is a separate capture clock and always requires the existing WDSP
    // variable-rate matcher. Preserve the production-default bypass for TCI
    // browser audio unless its explicit experimental opt-in is set.
    let mut audio_source = audio_source;
    let mut mic_rmatch = tx_audio_requires_rmatch(audio_source, tx_mic_rmatch_enabled())
        .then(|| MicRateMatcher::new(tx_mic_prefill_samples));
    let startup_settle_blocks = session.startup_settle_blocks();
    let keyable_mic_window = session.keyable_mic_window();
    let qualify_mic_at_dsp_input = session.qualify_mic_at_dsp_input();
    let recreate_wdsp_on_arm = session.recreate_wdsp_on_arm();
    let defer_model_changes_while_keyed = session.defer_model_changes_while_keyed();
    let max_duc_iq_batch_packets = session
        .max_duc_iq_batch_packets()
        .clamp(1, MAX_DUC_PACKETS_PER_LOOP);
    let mut key_qualification = KeyQualification::new(session.key_qualification_packets());
    let mut logged_keyable_mic_input = false;

    println!(
        "saturn-bridge: TX thread started; audio_source={} watchdog={}s mic_prefill={} samples ({:.1}ms) mic_rmatch={} ingress_capacity={} settle_blocks={} key_qualify_packets={} mic_window={}ms",
        audio_source.as_str(),
        tx_watchdog.as_secs(),
        tx_mic_prefill_samples,
        tx_mic_prefill_ms,
        mic_rmatch.is_some() as u8,
        crate::tx_audio::TX_AUDIO_INGRESS_CAPACITY,
        startup_settle_blocks,
        key_qualification.required,
        keyable_mic_window.as_millis()
    );

    let mut pending_commands: VecDeque<TxCommand> = VecDeque::new();

    let explicit_exit = scheduler::drive(&stop_flag, || {
        let mut did_work = false;

        // Bound command draining so synchronized feedback traffic cannot starve
        // the fixed-cadence DUC IQ producer.
        for _ in 0..MAX_TX_COMMANDS_PER_LOOP {
            match next_tx_command(&mut pending_commands, &cmd_rx) {
                Ok(TxCommand::SelectAudioSource(source)) => {
                    let mut model = radio_model.lock_unpoisoned();
                    if state == TxState::Idle
                        && model.desired.tx_phase == TxPhase::Rx
                        && !model.desired.tx_enabled
                    {
                        audio_source = source;
                        session.stop_monitor();
                        pending_mic_samples.clear();
                        wdsp_tx.pending_iq.clear();
                        mic_accept_after = Instant::now();
                        mic_rmatch = tx_audio_requires_rmatch(source, tx_mic_rmatch_enabled())
                            .then(|| MicRateMatcher::new(tx_mic_prefill_samples));
                        model.satp.source = source;
                        model.satp.generation = model.satp.generation.wrapping_add(1);
                    }
                    model.satp.pending_source = false;
                }
                Ok(TxCommand::Arm {
                    rf_enabled: arm_rf_enabled,
                }) => {
                    if state == TxState::Idle {
                        if let Some(p) = &capture {
                            p.begin();
                        }
                        state = TxState::Armed;
                        rf_enabled = arm_rf_enabled;
                        let now = Instant::now();
                        tx_armed_at = now;
                        last_zero_iq_log_at = now;
                        if recreate_wdsp_on_arm || wdsp_tx.needs_recreate() {
                            // needs_recreate: the last unkey's down-slew flush
                            // did not complete (B1 §2.1 fallback) — never arm
                            // a channel with possibly inconsistent buffers.
                            // Native channel creation can take longer than the
                            // SATP loss window. Use a snapshot so the receiver
                            // can continue draining packets and refreshing its
                            // source-liveness timestamp while WDSP is rebuilt.
                            let model = radio_model.lock_unpoisoned().clone();
                            wdsp_tx.recreate_channel(&model);
                            println!(
                                "saturn-bridge: TX native WDSP channel recreated for clean arm"
                            );
                        }
                        // Startup-settling blocks are deliberately discarded,
                        // not the running WDSP output diagnostic window.
                        wdsp_tx.set_signal_capture(None);
                        wdsp_tx.set_active(true);
                        {
                            let model = radio_model.lock_unpoisoned();
                            wdsp_tx.sync_model(&model);
                            two_tone = model.desired.two_tone_enabled;
                            if let Err(e) = session.send_duc_specific(&model) {
                                eprintln!("saturn-bridge: TX thread: duc_specific error: {e}");
                            }
                        }
                        settle_wdsp_tx(&mut wdsp_tx, startup_settle_blocks);
                        wdsp_tx.set_signal_capture(capture.clone());
                        if startup_settle_blocks != 0 {
                            println!(
                                "saturn-bridge: TX startup filters settled with {} zero-input WDSP blocks",
                                startup_settle_blocks
                            );
                        }
                        // Native setup may take a second. Start a fresh ingress
                        // epoch and pacing clock AFTER it completes; queued
                        // pre-setup speech must not become delayed on-air audio.
                        let now = Instant::now();
                        mic_accept_after = now;
                        stale_mic_frames = 0;
                        backlog_dropped_samples = 0;
                        last_mic_audio_at = now;
                        next_mic_dsp_at = now;
                        next_duc_iq_at = now;
                        pending_mic_samples.clear();
                        if let Some(matcher) = mic_rmatch.as_mut() {
                            matcher.reset();
                        }
                        mic_queue_underruns = 0;
                        // WDSP rmatch starts half-full with silence, which is
                        // the configured prefill/latency setpoint. The legacy
                        // queue still waits until it reaches that setpoint.
                        mic_output_started = mic_rmatch.is_some();
                        last_mic_output_sample = 0.0;
                        keepalive_active = false;
                        keepalive_resume_frames = 0;
                        mic_frame_count = 0;
                        duc_packet_count = 0;
                        tx_display_buffer.clear();
                        tx_display_peak = 0.0;
                        last_diag_at = now;
                        last_diag_event_at = now;
                        first_mic_audio_at = None;
                        first_iq_at = None;
                        first_keyable_iq_at = None;
                        keyed_at = None;
                        last_keyable_mic_at = None;
                        logged_keyable_mic_input = false;
                        key_qualification.reset();
                        pure_signal_last_sequence = None;
                        pure_signal_last_feedback_at = None;
                        pure_signal_feedback_packets = 0;
                        pure_signal_feedback_gaps = 0;
                        pure_signal_last_calibration_count = 0;
                        pure_signal_fault_active = false;
                        // Publish readiness only after the slow native setup
                        // and every consumer-side queue reset have completed.
                        // SATP uses this edge to discard pre-arm audio and
                        // begin forwarding a fresh jitter-buffer epoch.
                        audio_stats.mark_pipeline_armed(rf_enabled);
                        println!(
                            "saturn-bridge: TX armed; waiting for mic audio + nonzero DUC IQ{}",
                            if rf_enabled { "" } else { " (RF disabled)" }
                        );
                        did_work = true;
                    }
                }
                #[cfg(feature = "offline-puresignal-owner-adapters")]
                Ok(TxCommand::PureSignalAuthorizedArm(_))
                | Ok(TxCommand::MeasurementOnly(_))
                | Ok(TxCommand::PureSignalFaultAck(_))
                | Ok(TxCommand::PureSignalOwnerConfig(_)) => {
                    // This legacy native owner has NOT been migrated. Never
                    // fall back to Arm, create a second native owner or key on
                    // an envelope accidentally routed to the wrong consumer.
                    if state != TxState::Idle {
                        do_unkey(
                            session.as_ref(),
                            &radio_model,
                            &mut wdsp_tx,
                            &event_tx,
                            state,
                        );
                    }
                    pending_mic_samples.clear();
                    wdsp_tx.pending_iq.clear();
                    eprintln!("saturn-bridge: authorized PureSignal arm sent to unmigrated TX owner; stopped");
                    return scheduler::Turn::Exit;
                }
                Ok(TxCommand::Disarm) => {
                    if state != TxState::Idle {
                        do_unkey(
                            session.as_ref(),
                            &radio_model,
                            &mut wdsp_tx,
                            &event_tx,
                            state,
                        );
                        state = TxState::Idle;
                        rf_enabled = false;
                        two_tone = false;
                        key_qualification.reset();
                        keepalive_active = false;
                        keepalive_resume_frames = 0;
                        tx_display_buffer.clear();
                        tx_display_peak = 0.0;
                        did_work = true;
                    }
                }
                Ok(TxCommand::PureSignalFeedback {
                    sequence,
                    tx_reference,
                    rx_feedback,
                    received_at,
                }) => {
                    if state == TxState::Keyed {
                        if let Some(expected) =
                            pure_signal_last_sequence.map(|value| value.wrapping_add(1))
                        {
                            pure_signal_feedback_gaps = pure_signal_feedback_gaps
                                .saturating_add(puresignal_sequence_gap(expected, sequence));
                        }
                        pure_signal_last_sequence = Some(sequence);
                        pure_signal_last_feedback_at = Some(received_at);
                        pure_signal_feedback_packets =
                            pure_signal_feedback_packets.saturating_add(1);

                        if pure_signal_fault_active {
                            pure_signal_fault_active = false;
                            wdsp_tx.reset_puresignal();
                            wdsp_tx.set_puresignal_mox(true);
                        }

                        if let Some(diag) =
                            wdsp_tx.push_puresignal_feedback(&tx_reference, &rx_feedback)
                        {
                            let mut model = radio_model.lock_unpoisoned();
                            if diag.calibration_count != pure_signal_last_calibration_count {
                                pure_signal_last_calibration_count = diag.calibration_count;
                                if model.desired.pure_signal_auto_attenuate {
                                    let adjusted = puresignal_auto_attenuation(
                                        diag.feedback_level,
                                        model.desired.pure_signal_attenuation_db,
                                    );
                                    if adjusted != model.desired.pure_signal_attenuation_db {
                                        model.desired.pure_signal_attenuation_db = adjusted;
                                        wdsp_tx.reset_puresignal();
                                        if let Err(error) = session.send_duc_specific(&model) {
                                            eprintln!(
                                                "saturn-bridge: PureSignal attenuation update failed: {error}"
                                            );
                                        }
                                    }
                                }
                            }
                            if pure_signal_last_status_at.elapsed() >= PURE_SIGNAL_STATUS_PERIOD {
                                let _ =
                                    event_tx.send(TxEvent::PureSignalStatus(PureSignalStatus {
                                        state: diag.state,
                                        feedback_level: diag.feedback_level,
                                        calibration_count: diag.calibration_count,
                                        correcting: diag.correcting,
                                        max_tx: diag.max_tx,
                                        feedback_packets: pure_signal_feedback_packets,
                                        feedback_gaps: pure_signal_feedback_gaps,
                                        attenuation_db: model.desired.pure_signal_attenuation_db,
                                    }));
                                pure_signal_last_status_at = Instant::now();
                            }
                        }
                        did_work = true;
                    }
                }
                Ok(TxCommand::PureSignalReset) => {
                    wdsp_tx.reset_puresignal();
                    pure_signal_last_calibration_count = 0;
                    pure_signal_fault_active = false;
                    did_work = true;
                }
                Ok(TxCommand::ModelChanged) => {
                    if should_defer_model_change(state, defer_model_changes_while_keyed) {
                        println!("saturn-bridge: TX DSP model change deferred until next arm");
                    } else {
                        let model = radio_model.lock_unpoisoned();
                        wdsp_tx.sync_model(&model);
                        two_tone = model.desired.two_tone_enabled;
                    }
                    did_work = true;
                }
                Ok(TxCommand::Shutdown) => {
                    if state != TxState::Idle {
                        do_unkey(
                            session.as_ref(),
                            &radio_model,
                            &mut wdsp_tx,
                            &event_tx,
                            state,
                        );
                    }
                    println!("saturn-bridge: TX thread shutting down");
                    return scheduler::Turn::Exit;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if state != TxState::Idle {
                        do_unkey(
                            session.as_ref(),
                            &radio_model,
                            &mut wdsp_tx,
                            &event_tx,
                            state,
                        );
                    }
                    println!("saturn-bridge: TX thread: command channel closed");
                    return scheduler::Turn::Exit;
                }
            }
        }

        // Realtime audio has its own bounded queue so media can never bury a
        // PTT release or shutdown command. Only the configured source enters
        // the shared WDSP/DUC path; the other source is explicitly rejected.
        for _ in 0..MAX_TX_AUDIO_MESSAGES_PER_LOOP {
            match audio_rx.try_recv() {
                Ok(TxAudioMessage::Flush(source)) => {
                    audio_stats.on_dequeued();
                    audio_stats.on_flush_processed();
                    if source == audio_source {
                        pending_mic_samples.clear();
                        if let Some(matcher) = mic_rmatch.as_mut() {
                            matcher.reset();
                        }
                        mic_output_started = mic_rmatch.is_some();
                        last_mic_output_sample = 0.0;
                    }
                    did_work = true;
                }
                Ok(TxAudioMessage::Frames(frame)) => {
                    audio_stats.on_dequeued();
                    if frame.source != audio_source {
                        audio_stats.on_rejected_source(frame.source);
                        did_work = true;
                        continue;
                    }
                    if state == TxState::Idle {
                        audio_stats.on_rejected_idle(frame.source);
                        did_work = true;
                        continue;
                    }

                    if !mic_frame_is_fresh(
                        frame.enqueued_at,
                        mic_accept_after,
                        Instant::now(),
                        mic_max_age,
                    ) {
                        stale_mic_frames = stale_mic_frames.saturating_add(1);
                        did_work = true;
                        continue;
                    }

                    let channels = frame.channels;
                    let sample_rate_hz = frame.sample_rate_hz;
                    let source = frame.source;
                    let mono = mic_samples_to_mono(frame.samples.as_slice(), channels);
                    audio_stats.on_accepted(source, mono.len());
                    let mic_peak = mono.iter().fold(0.0f32, |p, s| p.max(s.abs()));
                    if mic_peak >= TX_KEY_MIC_PEAK_THRESHOLD && !logged_keyable_mic_input {
                        logged_keyable_mic_input = true;
                        println!(
                            "saturn-bridge: TX {} audio detected (peak={:.4}, threshold={:.4})",
                            source.as_str(),
                            mic_peak,
                            TX_KEY_MIC_PEAK_THRESHOLD
                        );
                    }
                    if mic_peak >= TX_KEY_MIC_PEAK_THRESHOLD && !qualify_mic_at_dsp_input {
                        last_keyable_mic_at = Some(Instant::now());
                    }
                    if let Some(matcher) = mic_rmatch.as_mut() {
                        matcher.feed(&mono);
                    } else {
                        backlog_dropped_samples =
                            backlog_dropped_samples.saturating_add(extend_mic_input_queue(
                                &mut pending_mic_samples,
                                &mono,
                                mic_queue_limit,
                            ));
                    }
                    mic_frame_count = mic_frame_count.saturating_add(1);
                    last_mic_audio_at = frame.enqueued_at;
                    if first_mic_audio_at.is_none() {
                        first_mic_audio_at = Some(last_mic_audio_at);
                    }
                    if mic_frame_count == 1 || last_diag_at.elapsed() >= Duration::from_millis(500)
                    {
                        let diag = wdsp_tx.diagnostics();
                        println!(
                            "saturn-bridge: TX diag source={} mic_frame={} channels={} sample_rate={}Hz mono_samples={} queue_samples={} underruns={} total_samples={} input_peak={:.4} output_peak={:.4} wdsp_mic_pk={:.1}dB wdsp_out_pk={:.1}dB iq_pairs={} queue_limit={} stale_frames={} backlog_dropped_samples={}",
                            source.as_str(),
                            mic_frame_count,
                            channels,
                            sample_rate_hz,
                            mono.len(),
                            pending_mic_samples.len(),
                            mic_queue_underruns,
                            diag.total_input_samples,
                            diag.input_peak,
                            diag.output_peak,
                            diag.mic_peak_db,
                            diag.out_peak_db,
                            diag.total_output_pairs,
                            mic_queue_limit,
                            stale_mic_frames,
                            backlog_dropped_samples
                        );
                        last_diag_at = Instant::now();
                    }
                    if keepalive_active {
                        keepalive_resume_frames = keepalive_resume_frames.saturating_add(1);
                        if keepalive_resume_frames >= TX_KEEPALIVE_RESUME_FRAMES {
                            keepalive_active = false;
                            keepalive_resume_frames = 0;
                            println!("saturn-bridge: TX live audio resumed");
                        }
                    } else {
                        keepalive_resume_frames = 0;
                    }
                    did_work = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }

        if state == TxState::Keyed && !pure_signal_fault_active {
            let model = radio_model.lock_unpoisoned();
            if model.desired.pure_signal_enabled {
                let feedback_stale = pure_signal_last_feedback_at
                    .map(|received_at| received_at.elapsed() > PURE_SIGNAL_FEEDBACK_TIMEOUT)
                    .unwrap_or_else(|| {
                        keyed_at
                            .map(|started_at| started_at.elapsed() > PURE_SIGNAL_FEEDBACK_TIMEOUT)
                            .unwrap_or(false)
                    });
                if feedback_stale {
                    pure_signal_fault_active = true;
                    wdsp_tx.set_puresignal_mox(false);
                    wdsp_tx.reset_puresignal();
                    let _ = event_tx.send(TxEvent::PureSignalStatus(PureSignalStatus {
                        state: PureSignalState::Fault,
                        feedback_level: 0,
                        calibration_count: pure_signal_last_calibration_count,
                        correcting: false,
                        max_tx: 0.0,
                        feedback_packets: pure_signal_feedback_packets,
                        feedback_gaps: pure_signal_feedback_gaps,
                        attenuation_db: model.desired.pure_signal_attenuation_db,
                    }));
                    eprintln!("saturn-bridge: PureSignal feedback timeout; correction bypassed");
                }
            }
        }

        // TX watchdog — auto-unkey after the configured maximum transmit time.
        if state != TxState::Idle && tx_armed_at.elapsed() >= tx_watchdog {
            eprintln!(
                "saturn-bridge: TX watchdog timeout ({}s), auto-unkeying",
                tx_watchdog.as_secs()
            );
            do_unkey(
                session.as_ref(),
                &radio_model,
                &mut wdsp_tx,
                &event_tx,
                state,
            );
            state = TxState::Idle;
            rf_enabled = false;
            two_tone = false;
            key_qualification.reset();
            keepalive_active = false;
            keepalive_resume_frames = 0;
            tx_display_buffer.clear();
            tx_display_peak = 0.0;
            did_work = true;
        }

        // TX source-stall watchdog (Phase 0B B1, watchdog (d)): loss of real
        // mic-frame arrival while armed/keyed forces the RF-safe dekey path.
        // last_mic_audio_at is written only on Arm and accepted audio ingress
        // arrival — keepalive zero-fill never refreshes it (INV-4). Two-tone
        // is self-sourced and exempt; watchdogs (a)-(c) still bound it.
        if state != TxState::Idle
            && !two_tone
            && last_mic_audio_at.elapsed() >= tx_source_stall_limit
        {
            tx_source_stall_count = tx_source_stall_count.saturating_add(1);
            eprintln!(
                "saturn-bridge: TX source stall ({}ms without mic frames), auto-unkeying (TX_SOURCE_STALL, count={})",
                tx_source_stall_limit.as_millis(),
                tx_source_stall_count
            );
            do_unkey(
                session.as_ref(),
                &radio_model,
                &mut wdsp_tx,
                &event_tx,
                state,
            );
            state = TxState::Idle;
            rf_enabled = false;
            two_tone = false;
            key_qualification.reset();
            keepalive_active = false;
            keepalive_resume_frames = 0;
            tx_display_buffer.clear();
            tx_display_peak = 0.0;
            did_work = true;
        }

        // Feed WDSP TX from a steady 48 kHz clock. Browser mic callbacks can
        // arrive with scheduler jitter; queue them here and clock fixed-size
        // blocks into WDSP so DUC IQ leaves at a stable cadence.
        if state == TxState::Armed || state == TxState::Keyed {
            let now = Instant::now();
            if !two_tone && !mic_output_started {
                if mic_rmatch.is_some() || pending_mic_samples.len() >= tx_mic_prefill_samples {
                    mic_output_started = true;
                    next_mic_dsp_at = now;
                }
            }
            let mut sent = 0usize;
            while (two_tone || mic_output_started) && now >= next_mic_dsp_at && sent < 8 {
                let mut block = Vec::with_capacity(TX_MIC_SAMPLES_PER_DSP_BLOCK);
                let mut block_underrun = false;
                if two_tone {
                    block.resize(TX_MIC_SAMPLES_PER_DSP_BLOCK, 0.0);
                } else if let Some(matcher) = mic_rmatch.as_mut() {
                    block_underrun = matcher.take_block(&mut block);
                } else {
                    for _ in 0..TX_MIC_SAMPLES_PER_DSP_BLOCK {
                        block.push(match pending_mic_samples.pop_front() {
                            Some(sample) => {
                                last_mic_output_sample = sample;
                                sample
                            }
                            None => {
                                block_underrun = true;
                                if last_mic_audio_at.elapsed() < TX_SILENCE_GAP {
                                    last_mic_output_sample
                                } else {
                                    0.0
                                }
                            }
                        });
                    }
                }
                if !two_tone && block_underrun {
                    mic_queue_underruns = mic_queue_underruns.saturating_add(1);
                }
                let block_peak = block
                    .iter()
                    .fold(0.0f32, |current, sample| current.max(sample.abs()));
                wdsp_tx.push_mic(&block);
                // Qualify the mic at the point its block enters WDSP, not when
                // a browser callback happens to arrive. This keeps the gate
                // aligned with the IQ that WDSP subsequently produces.
                if qualify_mic_at_dsp_input && block_peak >= TX_KEY_MIC_PEAK_THRESHOLD {
                    last_keyable_mic_at = Some(Instant::now());
                }
                next_mic_dsp_at += mic_block_period;
                sent += 1;
            }
            if sent > 0 {
                if two_tone {
                    last_mic_audio_at = now;
                    keepalive_active = false;
                } else if last_mic_audio_at.elapsed() >= TX_SILENCE_GAP && !keepalive_active {
                    keepalive_active = true;
                    keepalive_resume_frames = 0;
                    println!("saturn-bridge: TX silence fill active");
                }
                did_work = true;
            }
            if sent == 8 && now >= next_mic_dsp_at {
                next_mic_dsp_at = now + mic_block_period;
            }
        }

        if state == TxState::Idle {
            if !wdsp_tx.pending_iq.is_empty() {
                wdsp_tx.pending_iq.clear();
                did_work = true;
            }
        }

        // Drain WDSP TX IQ output to radio as DUC IQ packets. Idle is excluded
        // explicitly so stale WDSP output can never keep P2_app in TX after an
        // unkey or client disconnect.
        if state != TxState::Idle {
            let mut sent_this_loop = 0usize;
            let mut output_fault = false;
            while wdsp_tx.pending_iq.len() >= floats_per_packet
                && Instant::now() >= next_duc_iq_at
                && sent_this_loop < MAX_DUC_PACKETS_PER_LOOP
            {
                let batch_packets = duc_batch_packet_count(
                    state == TxState::Keyed || !rf_enabled,
                    wdsp_tx.pending_iq.len() / floats_per_packet,
                    max_duc_iq_batch_packets,
                    MAX_DUC_PACKETS_PER_LOOP - sent_this_loop,
                );
                let chunk_floats = batch_packets * floats_per_packet;
                let chunk: Vec<f32> = wdsp_tx.pending_iq.drain(..chunk_floats).collect();
                let mut chunk_consumed_on_key = false;
                next_duc_iq_at += duc_packet_period * batch_packets as u32;
                sent_this_loop += batch_packets;
                let peak = chunk
                    .iter()
                    .fold(0.0f32, |current, sample| current.max(sample.abs()));
                if first_iq_at.is_none() {
                    first_iq_at = Some(Instant::now());
                }
                let iq_is_keyable = duc_iq_packet_can_key_rf(rf_enabled, peak);
                if iq_is_keyable && first_keyable_iq_at.is_none() {
                    first_keyable_iq_at = Some(Instant::now());
                }

                {
                    // Publish each contiguous chunk exactly once, including
                    // the armed -> keyed transition. Display only, not RF proof.
                    for packet in chunk.chunks_exact(floats_per_packet) {
                        let packet_peak = packet
                            .iter()
                            .fold(0.0f32, |current, sample| current.max(sample.abs()));
                        maybe_publish_tx_iq_display(
                            &event_tx,
                            &mut tx_display_buffer,
                            &mut tx_display_peak,
                            tx_display_frame_floats,
                            packet_peak,
                            packet,
                        );
                    }
                }
                if state == TxState::Armed {
                    let mic_recent = last_keyable_mic_at
                        .map(|t| t.elapsed() < keyable_mic_window)
                        .unwrap_or(false);

                    if !rf_enabled {
                        let staged = {
                            let model = radio_model.lock_unpoisoned();
                            session.stage_iq_batch_rf_disabled(&model, &chunk)
                        };
                        if let Err(error) = staged {
                            eprintln!("saturn-bridge: TX RF-disabled DUC staging failed: {error}");
                            output_fault = true;
                            break;
                        }
                        if last_zero_iq_log_at.elapsed() >= TX_ZERO_IQ_LOG_INTERVAL {
                            let diag = wdsp_tx.diagnostics();
                            println!(
                            "saturn-bridge: TX armed with RF disabled; holding off key packet_peak={:.4} input_peak={:.4} output_peak={:.4} wdsp_out_pk={:.1}dB mic_recent={}",
                            peak, diag.input_peak, diag.output_peak, diag.out_peak_db, mic_recent
                        );
                            last_zero_iq_log_at = Instant::now();
                        }
                        did_work = true;
                        continue;
                    }

                    // Gate RF keying on BOTH conditions:
                    //  1. WDSP IQ output exceeds keying threshold (non-zero signal)
                    //  2. A recently processed mic block above the noise floor
                    //  3. The backend's required number of consecutive
                    //     eligible packets (direct XDMA rejects transients)
                    // This prevents keying from WDSP residual filter state or
                    // AMSQ gate leakage when the operator is not speaking.
                    // Two-tone bypasses the mic check since it generates signal
                    // internally via PostGen.
                    let mode = wdsp_tx.monitor_mode();
                    let source_recent = first_mic_audio_at.is_some()
                        && last_mic_audio_at.elapsed() < keyable_mic_window;
                    let can_key = can_key_rf(
                        rf_enabled,
                        peak,
                        key_source_qualified(mode, mic_recent, source_recent),
                        two_tone,
                    );
                    let key_is_qualified = key_qualification.observe(can_key);
                    if !key_is_qualified {
                        if last_zero_iq_log_at.elapsed() >= TX_ZERO_IQ_LOG_INTERVAL {
                            let diag = wdsp_tx.diagnostics();
                            println!(
                            "saturn-bridge: TX armed; waiting for qualified mic+IQ packet_peak={:.4} input_peak={:.4} output_peak={:.4} wdsp_out_pk={:.1}dB mic_recent={} iq_keyable={} consecutive={}/{}",
                            peak, diag.input_peak, diag.output_peak, diag.out_peak_db, mic_recent, iq_is_keyable,
                            key_qualification.consecutive, key_qualification.required
                        );
                            last_zero_iq_log_at = Instant::now();
                        }
                        did_work = true;
                        continue;
                    }

                    // A release already queued behind this arm cancels it, even
                    // when the command batch ended before reaching it. This
                    // early check spares a cancelled arm the hardware
                    // preparation below; the one that decides is the check at
                    // the commit point. Drop the packet; a release is handled at
                    // the top of the next pass, and an undetermined backlog is
                    // worked down by the same batches.
                    match cancellation_check(&mut pending_commands, &cmd_rx) {
                        CancellationCheck::Clear => {}
                        CancellationCheck::Cancelled => {
                            did_work = true;
                            continue;
                        }
                        CancellationCheck::Undetermined => {
                            if last_zero_iq_log_at.elapsed() >= TX_ZERO_IQ_LOG_INTERVAL {
                                eprintln!(
                                    "saturn-bridge: TX key deferred: command inspection limit ({MAX_TX_PENDING_COMMANDS}) reached behind the arm"
                                );
                                last_zero_iq_log_at = Instant::now();
                            }
                            did_work = true;
                            continue;
                        }
                    }

                    // First keyable mic+IQ packet — key the radio.
                    let diag = wdsp_tx.diagnostics();
                    let keyed = {
                        let mut model = radio_model.lock_unpoisoned();
                        if model.desired.pure_signal_enabled {
                            if let Err(e) = session.configure_puresignal_feedback() {
                                eprintln!(
                                    "saturn-bridge: PureSignal feedback configuration failed: {e}"
                                );
                                continue;
                            }
                            if let Err(e) = session.send_duc_specific(&model) {
                                eprintln!(
                                    "saturn-bridge: PureSignal TX-specific configuration failed: {e}"
                                );
                                continue;
                            }
                            wdsp_tx.set_puresignal_mox(true);
                        }
                        // Commit point. Waiting for the model lock and the
                        // preparation above can take long enough for a release
                        // to be queued, so decide here, after them and
                        // immediately before the key call. A release recorded
                        // before this check cancels the key (do_unkey, which
                        // runs when the release is read, also clears PureSignal
                        // MOX). A release after it takes the normal unkey path.
                        // Only a clear result commits; an undetermined backlog
                        // waits like a cancelled arm. The key call itself can
                        // block (direct XDMA configures the stream, prefills the
                        // FIFO and writes registers before asserting MOX), and a
                        // release that arrives during it is not seen until it
                        // returns.
                        if cancellation_check(&mut pending_commands, &cmd_rx)
                            != CancellationCheck::Clear
                        {
                            did_work = true;
                            continue;
                        }
                        model.desired.tx_enabled = true;
                        match session.try_key_with_iq(&model, &chunk) {
                            Ok(keyed) => keyed,
                            Err(error) => {
                                model.desired.tx_enabled = false;
                                eprintln!(
                                    "saturn-bridge: TX output failed while staging/keying: {error}"
                                );
                                output_fault = true;
                                false
                            }
                        }
                    };
                    if output_fault {
                        break;
                    }
                    if !keyed {
                        did_work = true;
                        continue;
                    }
                    chunk_consumed_on_key = true;
                    state = TxState::Keyed;
                    keyed_at = Some(Instant::now());
                    // Arming can wait for microphone prefill and backend FIFO
                    // prefill. Those intervals are not missed on-air packet
                    // deadlines: resetting here prevents a direct-XDMA backend
                    // from immediately bursting several artificial catch-up
                    // frames into an already prefilled DUC FIFO. Ordinary
                    // steady-state lateness still uses the bounded catch-up
                    // loop above.
                    next_duc_iq_at = Instant::now() + duc_packet_period;
                    let _ = event_tx.send(TxEvent::Keyed);
                    println!(
                    "saturn-bridge: TX state -> ON (packet_peak={:.4}, input_peak={:.4}, output_peak={:.4}, wdsp_mic_avg={:.1}dB, wdsp_alc_pk={:.1}dB, wdsp_out_avg={:.1}dB)",
                    peak,
                    diag.input_peak,
                    diag.output_peak,
                    diag.mic_avg_db,
                    diag.alc_peak_db,
                    diag.out_avg_db
                );
                }

                if !chunk_consumed_on_key {
                    // The transition packet is consumed by try_key_with_iq().
                    // Every later keyed packet uses the steady-state path.
                    if let Err(e) = session.send_duc_iq_batch(&chunk) {
                        eprintln!("saturn-bridge: TX thread: DUC IQ send error: {e}");
                        output_fault = true;
                        break;
                    }
                }
                duc_packet_count = duc_packet_count.saturating_add(batch_packets as u64);
                if state == TxState::Keyed && !two_tone {
                    session.monitor_iq(&chunk, wdsp_tx.monitor_mode());
                }
                if duc_packet_count == batch_packets as u64
                    || last_diag_at.elapsed() >= Duration::from_millis(500)
                {
                    println!(
                        "saturn-bridge: TX diag duc_packet={} batch_packets={} packet_peak={:.4}",
                        duc_packet_count, batch_packets, peak
                    );
                    last_diag_at = Instant::now();
                }
                did_work = true;
            }
            if output_fault {
                do_unkey(
                    session.as_ref(),
                    &radio_model,
                    &mut wdsp_tx,
                    &event_tx,
                    state,
                );
                state = TxState::Idle;
                rf_enabled = false;
                two_tone = false;
                key_qualification.reset();
                pending_mic_samples.clear();
                wdsp_tx.pending_iq.clear();
                println!("saturn-bridge: TX output fault forced receive state");
            }
        }

        if state != TxState::Idle && last_diag_event_at.elapsed() >= Duration::from_secs(1) {
            let mic_recent = last_keyable_mic_at
                .map(|t| t.elapsed() < keyable_mic_window)
                .unwrap_or(false);
            publish_tx_diagnostics(
                &event_tx,
                &wdsp_tx,
                state,
                rf_enabled,
                tx_armed_at,
                first_mic_audio_at,
                first_iq_at,
                first_keyable_iq_at,
                mic_recent,
                keyed_at,
                mic_frame_count,
                duc_packet_count,
                mic_rmatch.as_ref().map(MicRateMatcher::diags),
                audio_source,
                audio_stats.as_ref(),
            );
            last_diag_event_at = Instant::now();
        } else if state == TxState::Idle {
            audio_stats.mark_pipeline_idle();
        }

        #[cfg(feature = "managed-puresignal")]
        if let Some(input) = correction_poll.due() {
            if let Ok(model) = radio_model.try_lock() {
                wdsp_tx.observe_correction(&input, &model, state == TxState::Keyed);
            }
        }
        scheduler::Turn::Continue {
            worked: did_work,
            active: state != TxState::Idle,
        }
    });
    if explicit_exit {
        return;
    }

    if state != TxState::Idle {
        do_unkey(
            session.as_ref(),
            &radio_model,
            &mut wdsp_tx,
            &event_tx,
            state,
        );
    }
    println!("saturn-bridge: TX thread stopped");
}

#[allow(clippy::too_many_arguments)]
fn publish_tx_diagnostics(
    event_tx: &Sender<TxEvent>,
    wdsp_tx: &WdspTxEngine,
    state: TxState,
    rf_enabled: bool,
    tx_armed_at: Instant,
    first_mic_audio_at: Option<Instant>,
    first_iq_at: Option<Instant>,
    first_keyable_iq_at: Option<Instant>,
    mic_recent: bool,
    keyed_at: Option<Instant>,
    mic_frame_count: u64,
    duc_packet_count: u64,
    mic_rmatch: Option<MicRmatchDiags>,
    audio_source: TxAudioSource,
    audio_stats: &TxAudioIngressStats,
) {
    let diag = wdsp_tx.diagnostics();
    let mic_rmatch_enabled = mic_rmatch.is_some();
    let rmatch = mic_rmatch.unwrap_or_default();
    let ingress = audio_stats.snapshot();
    audio_stats.update_pipeline(
        state.as_str(),
        rf_enabled,
        mic_frame_count,
        duc_packet_count,
        diag.total_input_samples,
        diag.total_output_pairs,
        diag.pending_mic_floats,
        diag.pending_iq_floats,
        mic_rmatch_enabled,
        rmatch.underflows,
        rmatch.overflows,
        rmatch.var_ratio,
    );
    let _ = event_tx.send(TxEvent::Diagnostics(TxDiagnostics {
        state: state.as_str(),
        rf_enabled,
        mic_frames: mic_frame_count,
        duc_packets: duc_packet_count,
        armed_ms: tx_armed_at.elapsed().as_millis() as u64,
        first_mic_ms: first_mic_audio_at
            .map(|instant| instant.duration_since(tx_armed_at).as_millis() as u64),
        first_iq_ms: first_iq_at
            .map(|instant| instant.duration_since(tx_armed_at).as_millis() as u64),
        first_keyable_iq_ms: first_keyable_iq_at
            .map(|instant| instant.duration_since(tx_armed_at).as_millis() as u64),
        mic_recent,
        keyed_ms: keyed_at.map(|instant| instant.duration_since(tx_armed_at).as_millis() as u64),
        input_peak: diag.input_peak,
        output_peak: diag.output_peak,
        mic_peak_db: diag.mic_peak_db,
        comp_peak_db: diag.comp_peak_db,
        comp_avg_db: diag.comp_avg_db,
        alc_peak_db: diag.alc_peak_db,
        alc_avg_db: diag.alc_avg_db,
        alc_gain_db: diag.alc_gain_db,
        out_peak_db: diag.out_peak_db,
        total_input_samples: diag.total_input_samples,
        total_output_pairs: diag.total_output_pairs,
        pending_mic_floats: diag.pending_mic_floats,
        pending_iq_floats: diag.pending_iq_floats,
        mic_rmatch_enabled,
        mic_rmatch_underflows: rmatch.underflows,
        mic_rmatch_overflows: rmatch.overflows,
        mic_rmatch_var_ratio: rmatch.var_ratio,
        mic_rmatch_ringsize: rmatch.ringsize,
        mic_rmatch_nring: rmatch.nring,
        audio_source: audio_source.as_str(),
        audio_ingress_depth: ingress.queue_depth,
        audio_ingress_high_water: ingress.queue_high_water,
        satp_frames_enqueued: ingress.satp_frames_enqueued,
        satp_samples_enqueued: ingress.satp_samples_enqueued,
        satp_frames_queue_full: ingress.satp_frames_queue_full,
        satp_samples_queue_full: ingress.satp_samples_queue_full,
        satp_frames_accepted: ingress.satp_frames_accepted,
        satp_samples_accepted: ingress.satp_samples_accepted,
        satp_frames_rejected_idle: ingress.satp_frames_rejected_idle,
        satp_frames_rejected_source: ingress.satp_frames_rejected_source,
        tci_frames_enqueued: ingress.tci_frames_enqueued,
        tci_samples_enqueued: ingress.tci_samples_enqueued,
        tci_frames_queue_full: ingress.tci_frames_queue_full,
        tci_samples_queue_full: ingress.tci_samples_queue_full,
        tci_frames_accepted: ingress.tci_frames_accepted,
        tci_samples_accepted: ingress.tci_samples_accepted,
        tci_frames_rejected_idle: ingress.tci_frames_rejected_idle,
        tci_frames_rejected_source: ingress.tci_frames_rejected_source,
    }));
}

fn should_publish_tx_iq_display(
    _frame_peak: f32,
    frame_float_count: usize,
    target_float_count: usize,
) -> bool {
    // Always publish once we have enough samples — the browser display
    // should show the TX noise floor during silence, not go blank.
    frame_float_count >= target_float_count
}

fn maybe_publish_tx_iq_display(
    event_tx: &Sender<TxEvent>,
    display_buffer: &mut Vec<f32>,
    display_peak: &mut f32,
    target_float_count: usize,
    peak: f32,
    chunk: &[f32],
) {
    display_buffer.extend_from_slice(chunk);
    *display_peak = (*display_peak).max(peak);
    if should_publish_tx_iq_display(*display_peak, display_buffer.len(), target_float_count) {
        let _ = event_tx.send(TxEvent::TxIqFrame {
            sample_rate_hz: WDSP_TX_IQ_RATE_HZ,
            iq_samples: display_buffer.clone(),
        });
        display_buffer.clear();
        *display_peak = 0.0;
    } else if display_buffer.len() >= target_float_count {
        display_buffer.clear();
        *display_peak = 0.0;
    }
}

fn tx_watchdog_duration() -> Duration {
    env::var("SATURN_REMOTE_TX_WATCHDOG_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .map(|duration| duration.clamp(MIN_TX_WATCHDOG, MAX_TX_WATCHDOG))
        .unwrap_or(DEFAULT_TX_WATCHDOG)
}

fn tx_mic_prefill_samples() -> usize {
    let prefill_ms = env::var("SATURN_BRIDGE_TX_MIC_PREFILL_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok());
    tx_mic_prefill_samples_for_ms(prefill_ms)
}

fn tx_mic_rmatch_enabled() -> bool {
    tx_mic_rmatch_enabled_from(env::var("SATURN_BRIDGE_TX_MIC_RMATCH").ok().as_deref())
}

fn tx_mic_rmatch_enabled_from(value: Option<&str>) -> bool {
    match value.map(str::to_ascii_lowercase).as_deref() {
        Some("1" | "true" | "yes" | "on") => true,
        Some("0" | "false" | "no" | "off") | None => false,
        Some(_) => false,
    }
}

fn tx_audio_requires_rmatch(source: TxAudioSource, tci_rmatch_opt_in: bool) -> bool {
    source == TxAudioSource::Satp || tci_rmatch_opt_in
}

fn tx_source_stall_limit_for_ms(stall_ms: Option<u64>) -> Duration {
    stall_ms
        .map(Duration::from_millis)
        .map(|duration| duration.clamp(MIN_TX_SOURCE_STALL, MAX_TX_SOURCE_STALL))
        .unwrap_or(DEFAULT_TX_SOURCE_STALL)
}

fn tx_source_stall_limit() -> Duration {
    tx_source_stall_limit_for_ms(
        env::var("SATURN_BRIDGE_TX_SOURCE_STALL_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok()),
    )
}

fn tx_mic_prefill_samples_for_ms(prefill_ms: Option<u64>) -> usize {
    prefill_ms
        .map(|ms| {
            let clamped = ms.clamp(MIN_TX_MIC_PREFILL_MS, MAX_TX_MIC_PREFILL_MS);
            ((clamped * 48_000).div_ceil(1_000)) as usize
        })
        .unwrap_or(DEFAULT_TX_MIC_PREFILL_SAMPLES)
}

fn puresignal_auto_attenuation(feedback_level: i32, current_db: u8) -> u8 {
    if (140..=165).contains(&feedback_level) {
        return current_db.min(31);
    }
    let delta = if feedback_level > 275 {
        15
    } else if feedback_level < 25 {
        -15
    } else {
        (20.0 * (f64::from(feedback_level) / 152.293).log10()).round() as i32
    };
    (i32::from(current_db) + delta).clamp(0, 31) as u8
}

fn puresignal_sequence_gap(expected: u32, received: u32) -> u64 {
    let forward = received.wrapping_sub(expected);
    if forward < (1u32 << 31) {
        forward as u64
    } else {
        // Reordered or duplicate UDP traffic is not a forward packet loss.
        0
    }
}

fn mic_samples_to_mono(samples: &[f32], channels: u32) -> Cow<'_, [f32]> {
    if channels <= 1 {
        return Cow::Borrowed(samples);
    }

    let channel_count = channels as usize;
    Cow::Owned(
        samples
            .chunks_exact(channel_count)
            .map(|frame| frame[0])
            .collect(),
    )
}

fn mic_input_queue_limit(prefill_samples: usize) -> usize {
    // Keep configured jitter reserve plus two DSP blocks (21.3 ms), not a
    // permanent one-second backlog after startup or a scheduler pause.
    prefill_samples + 2 * TX_MIC_SAMPLES_PER_DSP_BLOCK
}

fn mic_frame_is_fresh(
    enqueued_at: Instant,
    epoch: Instant,
    now: Instant,
    max_age: Duration,
) -> bool {
    enqueued_at >= epoch && now.saturating_duration_since(enqueued_at) <= max_age
}

fn extend_mic_input_queue(queue: &mut VecDeque<f32>, samples: &[f32], limit: usize) -> usize {
    let overflow = queue
        .len()
        .saturating_add(samples.len())
        .saturating_sub(limit);
    let queued_overflow = overflow.min(queue.len());
    drop(queue.drain(..queued_overflow));
    queue.extend(samples[overflow - queued_overflow..].iter().copied());
    overflow
}

fn do_unkey(
    session: &dyn TxRadio,
    radio_model: &Mutex<RadioModel>,
    wdsp_tx: &mut WdspTxEngine,
    event_tx: &Sender<TxEvent>,
    prev_state: TxState,
) {
    if let Some(p) = session.signal_capture() {
        p.event(
            saturn_bridge::signal_diagnostics::Event::StopRequested,
            None,
        );
    }
    radio_model.lock_unpoisoned().desired.two_tone_enabled = false;
    session.stop_monitor();
    wdsp_tx.set_puresignal_mox(false);
    wdsp_tx.set_active(false);

    if prev_state == TxState::Keyed {
        // Send burst of tx=false high-priority packets for reliability.
        for i in 0..TX_UNKEY_BURST_COUNT {
            {
                let mut model = radio_model.lock_unpoisoned();
                model.desired.tx_enabled = false;
                if let Err(e) = session.send_high_priority(&model) {
                    eprintln!("saturn-bridge: TX thread: HP error on unkey burst {i}: {e}");
                }
            }
            if i == 0 {
                let _ = event_tx.send(TxEvent::Unkeyed);
            }
            if i < TX_UNKEY_BURST_COUNT - 1 {
                thread::sleep(TX_UNKEY_BURST_SPACING);
            }
        }
        println!("saturn-bridge: TX state -> OFF");
    } else if prev_state == TxState::Armed {
        {
            let mut model = radio_model.lock_unpoisoned();
            model.desired.tx_enabled = false;
            if let Err(e) = session.send_high_priority(&model) {
                eprintln!("saturn-bridge: TX thread: HP error on disarm: {e}");
            }
        }
        println!("saturn-bridge: TX disarmed (never keyed)");
        let _ = event_tx.send(TxEvent::Unkeyed);
    }

    let model = radio_model.lock_unpoisoned();
    if let Err(e) = session.configure_rx_ddc(
        model.desired.rx_ddc_index,
        model.desired.ddc0_sample_rate_khz,
        model.desired.ddc0_sample_size_bits,
        model.desired.ddc0_adc,
    ) {
        eprintln!("saturn-bridge: TX thread: RX DDC restore error on unkey: {e}");
    }
    if let Err(e) = session.send_duc_specific(&model) {
        eprintln!("saturn-bridge: TX thread: DUC specific error on unkey: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tx_source_stall_limit_clamps_and_defaults() {
        assert_eq!(tx_source_stall_limit_for_ms(None), DEFAULT_TX_SOURCE_STALL);
        assert_eq!(tx_source_stall_limit_for_ms(Some(100)), MIN_TX_SOURCE_STALL);
        assert_eq!(
            tx_source_stall_limit_for_ms(Some(60_000)),
            MAX_TX_SOURCE_STALL
        );
        assert_eq!(
            tx_source_stall_limit_for_ms(Some(3000)),
            Duration::from_millis(3000)
        );
    }

    #[test]
    fn rf_keying_requires_rf_enabled_and_nonzero_duc_iq() {
        assert!(!duc_iq_packet_can_key_rf(
            false,
            TX_KEY_IQ_PEAK_THRESHOLD * 2.0
        ));
        assert!(!duc_iq_packet_can_key_rf(
            true,
            TX_KEY_IQ_PEAK_THRESHOLD * 0.5
        ));
        assert!(duc_iq_packet_can_key_rf(true, TX_KEY_IQ_PEAK_THRESHOLD));
    }

    #[test]
    fn can_key_rf_requires_iq_and_mic_or_two_tone() {
        let iq_hi = TX_KEY_IQ_PEAK_THRESHOLD * 2.0;
        let iq_lo = TX_KEY_IQ_PEAK_THRESHOLD * 0.5;

        // RF disabled — never key
        assert!(!can_key_rf(false, iq_hi, true, false));
        assert!(!can_key_rf(false, iq_hi, true, true));

        // IQ below threshold — never key
        assert!(!can_key_rf(true, iq_lo, true, false));
        assert!(!can_key_rf(true, iq_lo, true, true));

        // IQ above threshold but no mic and no two-tone — don't key
        assert!(!can_key_rf(true, iq_hi, false, false));

        // IQ above threshold + recent mic — key
        assert!(can_key_rf(true, iq_hi, true, false));

        // IQ above threshold + two-tone (no mic) — key
        assert!(can_key_rf(true, iq_hi, false, true));

        // IQ above threshold + both — key
        assert!(can_key_rf(true, iq_hi, true, true));
    }

    #[test]
    fn am_silence_requires_live_source_but_not_speech() {
        use crate::radio_model::DemodMode::*;
        for mode in [Am, Sam] {
            assert!(key_source_qualified(mode, false, true));
            assert!(!key_source_qualified(mode, false, false));
            assert!(!can_key_rf(
                false,
                0.5,
                key_source_qualified(mode, false, true),
                false
            ));
            assert!(!can_key_rf(
                true,
                0.,
                key_source_qualified(mode, false, true),
                false
            ));
        }
        for mode in [Usb, Lsb, Dsb, DigU, DigL, Cwu, Cwl, Fm, Wfm, Unknown] {
            assert!(!key_source_qualified(mode, false, true), "{mode:?}");
            assert!(key_source_qualified(mode, true, true));
        }
    }

    #[test]
    fn key_qualification_requires_consecutive_eligible_packets() {
        let mut qualification = KeyQualification::new(3);
        assert!(!qualification.observe(true));
        assert!(!qualification.observe(true));
        assert!(!qualification.observe(false));
        assert_eq!(qualification.consecutive, 0);
        assert!(!qualification.observe(true));
        assert!(!qualification.observe(true));
        assert!(qualification.observe(true));
        assert!(qualification.observe(true));
    }

    #[test]
    fn key_qualification_clamps_zero_requirement_to_one() {
        let mut qualification = KeyQualification::new(0);
        assert_eq!(qualification.required, 1);
        assert!(qualification.observe(true));
    }

    #[test]
    fn direct_model_changes_are_deferred_only_while_keyed() {
        assert!(!should_defer_model_change(TxState::Idle, true));
        assert!(!should_defer_model_change(TxState::Armed, true));
        assert!(should_defer_model_change(TxState::Keyed, true));
        assert!(!should_defer_model_change(TxState::Keyed, false));
    }

    #[test]
    fn normal_backend_does_not_change_thread_scheduling() {
        assert!(configure_tx_thread_scheduling(None).unwrap().is_none());
    }

    #[test]
    fn puresignal_auto_attenuation_tracks_feedback_target_window() {
        assert_eq!(puresignal_auto_attenuation(152, 10), 10);
        assert_eq!(puresignal_auto_attenuation(300, 10), 25);
        assert_eq!(puresignal_auto_attenuation(10, 20), 5);
        assert_eq!(puresignal_auto_attenuation(300, 25), 31);
        assert_eq!(puresignal_auto_attenuation(10, 5), 0);
    }

    #[test]
    fn puresignal_gap_counter_handles_wrap_and_reordering() {
        assert_eq!(puresignal_sequence_gap(10, 12), 2);
        assert_eq!(puresignal_sequence_gap(u32::MAX, 0), 1);
        assert_eq!(puresignal_sequence_gap(10, 9), 0);
        assert_eq!(puresignal_sequence_gap(10, 10), 0);
    }

    #[test]
    fn tx_mic_prefill_samples_are_env_tunable_and_clamped() {
        assert_eq!(
            tx_mic_prefill_samples_for_ms(None),
            DEFAULT_TX_MIC_PREFILL_SAMPLES
        );
        assert_eq!(tx_mic_prefill_samples_for_ms(Some(240)), 11_520);
        assert_eq!(tx_mic_prefill_samples_for_ms(Some(1)), 960);
        assert_eq!(tx_mic_prefill_samples_for_ms(Some(1_000)), 12_000);
    }

    #[test]
    fn tx_mic_rmatch_is_experimental_and_requires_explicit_opt_in() {
        assert!(!tx_mic_rmatch_enabled_from(None));
        assert!(tx_mic_rmatch_enabled_from(Some("1")));
        assert!(tx_mic_rmatch_enabled_from(Some("yes")));
        assert!(!tx_mic_rmatch_enabled_from(Some("0")));
        assert!(!tx_mic_rmatch_enabled_from(Some("OFF")));
        assert!(!tx_mic_rmatch_enabled_from(Some("unexpected")));
    }

    #[test]
    fn satp_always_uses_destination_clock_rate_matching() {
        assert!(tx_audio_requires_rmatch(TxAudioSource::Satp, false));
        assert!(tx_audio_requires_rmatch(TxAudioSource::Satp, true));
        assert!(!tx_audio_requires_rmatch(TxAudioSource::Tci, false));
        assert!(tx_audio_requires_rmatch(TxAudioSource::Tci, true));
    }

    #[test]
    fn mic_samples_to_mono_preserves_explicit_mono_frames() {
        let samples = vec![0.1, 0.2, 0.3, 0.4];
        assert_eq!(mic_samples_to_mono(&samples, 1).as_ref(), samples);
    }

    #[test]
    fn mic_samples_to_mono_extracts_left_channel_from_stereo_frames() {
        let samples = vec![0.1, -0.1, 0.2, -0.2, 0.3, -0.3];
        assert_eq!(mic_samples_to_mono(&samples, 2).as_ref(), &[0.1, 0.2, 0.3]);
    }

    #[test]
    fn mic_input_queue_bulk_extend_drops_oldest_samples() {
        const TX_MIC_INPUT_QUEUE_MAX_SAMPLES: usize =
            DEFAULT_TX_MIC_PREFILL_SAMPLES + 2 * TX_MIC_SAMPLES_PER_DSP_BLOCK;
        let mut queue: VecDeque<f32> = (0..TX_MIC_INPUT_QUEUE_MAX_SAMPLES)
            .map(|sample| sample as f32)
            .collect();
        extend_mic_input_queue(
            &mut queue,
            &[
                TX_MIC_INPUT_QUEUE_MAX_SAMPLES as f32,
                (TX_MIC_INPUT_QUEUE_MAX_SAMPLES + 1) as f32,
            ],
            TX_MIC_INPUT_QUEUE_MAX_SAMPLES,
        );

        assert_eq!(queue.len(), TX_MIC_INPUT_QUEUE_MAX_SAMPLES);
        assert_eq!(queue.front(), Some(&2.0));
        assert_eq!(
            queue.back(),
            Some(&((TX_MIC_INPUT_QUEUE_MAX_SAMPLES + 1) as f32))
        );

        let oversized: Vec<f32> = (0..TX_MIC_INPUT_QUEUE_MAX_SAMPLES + 2)
            .map(|sample| sample as f32)
            .collect();
        queue.clear();
        extend_mic_input_queue(&mut queue, &oversized, TX_MIC_INPUT_QUEUE_MAX_SAMPLES);

        assert_eq!(queue.len(), TX_MIC_INPUT_QUEUE_MAX_SAMPLES);
        assert_eq!(queue.front(), Some(&2.0));
        assert_eq!(
            queue.back(),
            Some(&((TX_MIC_INPUT_QUEUE_MAX_SAMPLES + 1) as f32))
        );
    }

    #[test]
    fn mic_backlog_is_bounded_to_prefill_plus_two_blocks() {
        for prefill in [960, DEFAULT_TX_MIC_PREFILL_SAMPLES, 12_000] {
            let limit = mic_input_queue_limit(prefill);
            assert_eq!(limit, prefill + 1024);
            assert!(limit < 48_000);
            let mut queue = VecDeque::new();
            let mut dropped = 0;
            for n in 0..50 {
                dropped += extend_mic_input_queue(&mut queue, &vec![n as f32; 1024], limit);
                assert!(queue.len() <= limit);
            }
            assert_eq!(dropped + queue.len(), 50 * 1024);
            assert_eq!(queue.back(), Some(&49.0));
        }
    }

    #[test]
    fn slow_arm_and_previous_transmission_audio_cannot_enter_new_epoch() {
        let old_arm = Instant::now();
        let ready = old_arm + Duration::from_secs(1);
        let max_age = Duration::from_millis(64);
        for n in 0..50 {
            let enqueued = old_arm + Duration::from_millis(n * 20);
            assert!(!mic_frame_is_fresh(enqueued, ready, ready, max_age));
        }
        assert!(mic_frame_is_fresh(ready, ready, ready, max_age));
        assert!(mic_frame_is_fresh(ready, ready, ready + max_age, max_age));
        assert!(!mic_frame_is_fresh(
            ready,
            ready,
            ready + max_age + Duration::from_nanos(1),
            max_age
        ));
        let next_arm = ready + Duration::from_secs(2);
        assert!(!mic_frame_is_fresh(ready, next_arm, next_arm, max_age));
    }

    #[test]
    fn tx_iq_display_publish_requires_contiguous_frame() {
        let target = DUC_IQ_SAMPLES_PER_PACKET * 2 * TX_DISPLAY_DUC_PACKETS_PER_FRAME;
        assert!(!should_publish_tx_iq_display(
            TX_KEY_IQ_PEAK_THRESHOLD,
            target - 1,
            target
        ));
        assert!(should_publish_tx_iq_display(
            TX_KEY_IQ_PEAK_THRESHOLD,
            target,
            target
        ));
        // Display always publishes regardless of peak — shows noise floor
        assert!(should_publish_tx_iq_display(0.0, target, target));
    }

    #[test]
    fn duc_iq_packet_period_matches_192khz_packet_rate() {
        assert_eq!(duc_iq_packet_period(), Duration::from_micros(1250));
    }

    #[test]
    fn keyed_direct_output_batches_only_available_packets_within_loop_limit() {
        assert_eq!(duc_batch_packet_count(true, 12, 8, 8), 8);
        assert_eq!(duc_batch_packet_count(true, 3, 8, 8), 3);
        assert_eq!(duc_batch_packet_count(true, 8, 8, 5), 5);
    }

    #[test]
    fn armed_and_packet_backends_keep_single_packet_output() {
        assert_eq!(duc_batch_packet_count(false, 8, 8, 8), 1);
        assert_eq!(duc_batch_packet_count(true, 8, 1, 8), 1);
    }

    #[test]
    fn rf_inhibited_direct_output_can_exercise_the_batch_path() {
        assert_eq!(duc_batch_packet_count(true, 8, 8, 8), 8);
    }
}

/// Arm cancellation against a fake radio. These run the real TX worker loop
/// with the stub DSP, which can be told to emit keyable IQ, and assert on what
/// reaches `try_key_with_iq`.
#[cfg(all(test, saturn_bridge_stub_native))]
mod arm_cancellation_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    unsafe extern "C" {
        fn saturn_wdsp_stub_set_output_fill(value: f64, count: usize);
    }

    /// Number of doubles in the WDSP TX output buffer (2048 IQ pairs).
    const TX_OUTPUT_DOUBLES: usize = 4096;
    const WAIT: Duration = Duration::from_secs(5);

    #[derive(Default)]
    struct FakeTxRadio {
        key_calls: AtomicUsize,
        /// Runs once, on the worker thread, while the first Arm is being set
        /// up: the point at which a release can arrive during the rebuild.
        during_arm_setup: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// Runs once, inside `configure_puresignal_feedback`: pre-key
        /// preparation, after the worker's first cancellation check.
        during_prekey_feedback: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// Runs once, inside the second `send_duc_specific` call (the
        /// PureSignal preparation; the first is the arm setup).
        during_prekey_duc_specific: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        duc_specific_calls: AtomicUsize,
    }

    impl TxRadio for FakeTxRadio {
        fn startup_settle_blocks(&self) -> usize {
            // Called once on the worker thread before its loop starts: make
            // that thread's stub DSP emit a constant, keyable IQ level.
            unsafe { saturn_wdsp_stub_set_output_fill(0.5, TX_OUTPUT_DOUBLES) };
            0
        }
        fn recreate_wdsp_on_arm(&self) -> bool {
            true // as direct XDMA: a native rebuild on every arm
        }
        fn configure_puresignal_feedback(&self) -> TxRadioResult {
            if let Some(hook) = self.during_prekey_feedback.lock_unpoisoned().take() {
                hook();
            }
            Ok(())
        }
        fn send_duc_specific(&self, _model: &RadioModel) -> TxRadioResult {
            let hook = if self.duc_specific_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.during_arm_setup.lock_unpoisoned().take()
            } else {
                self.during_prekey_duc_specific.lock_unpoisoned().take()
            };
            if let Some(hook) = hook {
                hook();
            }
            Ok(())
        }
        fn send_high_priority(&self, _model: &RadioModel) -> TxRadioResult {
            Ok(())
        }
        fn try_key_with_iq(&self, _model: &RadioModel, _iq: &[f32]) -> Result<bool, String> {
            self.key_calls.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
        fn send_duc_iq(&self, _iq: &[f32]) -> TxRadioResult {
            Ok(())
        }
        fn configure_rx_ddc(&self, _: u8, _: u16, _: u8, _: u8) -> TxRadioResult {
            Ok(())
        }
    }

    struct Worker {
        radio: Arc<FakeTxRadio>,
        audio: Sender<TxAudioMessage>,
        commands: Option<Sender<TxCommand>>,
        events: Receiver<TxEvent>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl Worker {
        fn key_calls(&self) -> usize {
            self.radio.key_calls.load(Ordering::SeqCst)
        }

        /// Waits for an event matching `wanted`; false on timeout.
        fn wait_for(&self, wanted: impl Fn(&TxEvent) -> bool) -> bool {
            let deadline = Instant::now() + WAIT;
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                match self.events.recv_timeout(left) {
                    Ok(event) if wanted(&event) => return true,
                    Ok(_) => {}
                    Err(_) => return false,
                }
            }
            false
        }

        fn wait_unkeyed(&self) -> bool {
            self.wait_for(|event| matches!(event, TxEvent::Unkeyed))
        }

        fn wait_keyed(&self) -> bool {
            self.wait_for(|event| matches!(event, TxEvent::Keyed))
        }

        fn wait_keyed_with_fresh_audio(&self) -> bool {
            // Release clears two-tone. A new ordinary press must receive a
            // fresh source; keyable stub IQ alone must not satisfy that gate.
            let deadline = Instant::now() + WAIT;
            while Instant::now() < deadline {
                let frame = crate::tx_audio::TxAudioFrame {
                    enqueued_at: Instant::now(),
                    source: TxAudioSource::Tci,
                    samples: crate::tx_audio::TxAudioSamples::Dynamic(vec![0.5; 512]),
                    channels: 1,
                    sample_rate_hz: 48_000,
                };
                if self.audio.send(TxAudioMessage::Frames(frame)).is_err() {
                    return false;
                }
                match self.events.recv_timeout(Duration::from_millis(10)) {
                    Ok(TxEvent::Keyed) => return true,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return false,
                    _ => (),
                }
            }
            false
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(commands) = &self.commands {
                let _ = commands.send(TxCommand::Shutdown);
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn arm() -> TxCommand {
        TxCommand::Arm { rf_enabled: true }
    }

    type Hook = Option<Box<dyn FnOnce() + Send>>;

    /// What a test controls about the worker it starts.
    struct Options {
        two_tone: bool,
        pure_signal: bool,
        /// Keep a sender in the `Worker`. With false, the hooks hold the only
        /// senders, so a hook can close the command channel.
        keep_sender: bool,
        /// Commands already in the channel before the worker starts.
        queued: Vec<TxCommand>,
        during_arm_setup: Box<dyn FnOnce(Sender<TxCommand>) -> Hook>,
        during_prekey_feedback: Box<dyn FnOnce(Sender<TxCommand>) -> Hook>,
        during_prekey_duc_specific: Box<dyn FnOnce(Sender<TxCommand>) -> Hook>,
    }

    impl Options {
        fn new(queued: Vec<TxCommand>) -> Self {
            Self {
                two_tone: true,
                pure_signal: false,
                keep_sender: true,
                queued,
                during_arm_setup: Box::new(no_hook),
                during_prekey_feedback: Box::new(no_hook),
                during_prekey_duc_specific: Box::new(no_hook),
            }
        }
    }

    /// Starts the worker with `options.queued` already in its command channel,
    /// so a test controls exactly which commands the first batch contains.
    fn start_with(options: Options) -> Worker {
        let radio = Arc::new(FakeTxRadio::default());
        let (commands, command_rx) = mpsc::channel();
        for command in options.queued {
            commands.send(command).unwrap();
        }
        *radio.during_arm_setup.lock_unpoisoned() = (options.during_arm_setup)(commands.clone());
        *radio.during_prekey_feedback.lock_unpoisoned() =
            (options.during_prekey_feedback)(commands.clone());
        *radio.during_prekey_duc_specific.lock_unpoisoned() =
            (options.during_prekey_duc_specific)(commands.clone());
        let (audio_tx, audio_rx) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        let model = {
            let mut model = RadioModel::new(6, 7_215_000, 0, 384, 24, 2048, true, 4096, true);
            model.desired.two_tone_enabled = options.two_tone;
            model.desired.pure_signal_enabled = options.pure_signal;
            model.desired.tx_phase = TxPhase::Armed;
            Arc::new(Mutex::new(model))
        };
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let (radio, stop) = (radio.clone(), stop.clone());
            thread::spawn(move || {
                run(
                    radio,
                    model,
                    command_rx,
                    audio_rx,
                    Arc::new(TxAudioIngressStats::default()),
                    TxAudioSource::Tci,
                    event_tx,
                    stop,
                );
            })
        };
        Worker {
            radio,
            audio: audio_tx,
            commands: options.keep_sender.then_some(commands),
            events,
            stop,
            handle: Some(handle),
        }
    }

    fn start(
        two_tone: bool,
        queued: Vec<TxCommand>,
        during_arm_setup: impl FnOnce(Sender<TxCommand>) -> Hook + 'static,
    ) -> Worker {
        let mut options = Options::new(queued);
        options.two_tone = two_tone;
        options.during_arm_setup = Box::new(during_arm_setup);
        start_with(options)
    }

    fn no_hook(_: Sender<TxCommand>) -> Hook {
        None
    }

    /// A harmless command used to fill a drain batch.
    fn filler() -> TxCommand {
        TxCommand::PureSignalReset
    }

    fn full_batch_ending_in_arm() -> Vec<TxCommand> {
        let mut queued: Vec<TxCommand> = (0..MAX_TX_COMMANDS_PER_LOOP - 1)
            .map(|_| filler())
            .collect();
        queued.push(arm());
        queued
    }

    /// Positive control: without a release, the fake radio is keyed. If this
    /// fails, the harness cannot tell a cancelled arm from one that never
    /// became keyable, and every other test here would be vacuous.
    #[test]
    fn harness_keys_a_plain_two_tone_arm() {
        let worker = start(true, vec![arm()], no_hook);
        assert!(worker.wait_keyed(), "never keyed");
        assert_eq!(worker.key_calls(), 1);
    }

    #[test]
    fn without_two_tone_an_arm_with_no_microphone_audio_does_not_key() {
        // The microphone-recency gate is what normally keeps an idle arm from
        // keying; two-tone is the mode that bypasses it.
        let worker = start(false, vec![arm()], no_hook);
        thread::sleep(Duration::from_millis(500));
        assert_eq!(worker.key_calls(), 0);
    }

    #[test]
    fn release_queued_behind_an_arm_in_the_same_batch_never_keys() {
        let worker = start(true, vec![arm(), TxCommand::Disarm], no_hook);
        assert!(worker.wait_unkeyed());
        assert_eq!(worker.key_calls(), 0);
    }

    #[test]
    fn release_behind_an_arm_that_ends_a_full_batch_never_keys() {
        // The bounded drain stops after the Arm, so the release is not read
        // before the keying code runs in the same loop pass.
        let mut queued = full_batch_ending_in_arm();
        queued.push(TxCommand::Disarm);
        let worker = start(true, queued, no_hook);
        assert!(worker.wait_unkeyed());
        assert_eq!(
            worker.key_calls(),
            0,
            "a cancelled arm reached try_key_with_iq"
        );
    }

    #[test]
    fn release_arriving_during_the_native_rebuild_never_keys() {
        // The release lands while the Arm is being set up, behind a full batch.
        let worker = start(true, full_batch_ending_in_arm(), |commands| {
            Some(Box::new(move || {
                commands.send(TxCommand::Disarm).unwrap();
            }))
        });
        assert!(worker.wait_unkeyed());
        assert_eq!(
            worker.key_calls(),
            0,
            "a cancelled arm reached try_key_with_iq"
        );
    }

    #[test]
    fn release_arriving_during_the_rebuild_without_a_full_batch_never_keys() {
        let worker = start(true, vec![arm()], |commands| {
            Some(Box::new(move || {
                commands.send(TxCommand::Disarm).unwrap();
            }))
        });
        assert!(worker.wait_unkeyed());
        assert_eq!(worker.key_calls(), 0);
    }

    #[test]
    fn a_new_press_after_a_release_keys_and_the_cancelled_one_does_not() {
        // Arm, release and a genuinely new Arm are all queued behind a full
        // batch. Only the new press may reach the radio.
        let mut queued = full_batch_ending_in_arm();
        queued.push(TxCommand::Disarm);
        queued.push(arm());
        let worker = start(true, queued, no_hook);
        assert!(
            worker.wait_unkeyed(),
            "the cancelled arm must be released first"
        );
        assert!(
            worker.wait_keyed_with_fresh_audio(),
            "the new press never keyed"
        );
        assert_eq!(worker.key_calls(), 1);
    }

    #[test]
    fn a_new_press_issued_during_the_rebuild_keys_after_the_release() {
        let worker = start(true, full_batch_ending_in_arm(), |commands| {
            Some(Box::new(move || {
                commands.send(TxCommand::Disarm).unwrap();
                commands.send(arm()).unwrap();
            }))
        });
        assert!(worker.wait_unkeyed());
        assert!(
            worker.wait_keyed_with_fresh_audio(),
            "the new press never keyed"
        );
        assert_eq!(
            worker.key_calls(),
            1,
            "the cancelled arm keyed before the release was read"
        );
    }

    #[test]
    fn a_pending_shutdown_also_blocks_keying() {
        let mut queued = full_batch_ending_in_arm();
        queued.push(TxCommand::Shutdown);
        let worker = start(true, queued, no_hook);
        assert!(worker.wait_unkeyed());
        assert_eq!(worker.key_calls(), 0);
    }

    /// A release (or shutdown) queued while the worker prepares to key, after
    /// its first cancellation check, with a pause so the preparation is slow.
    fn release_then_pause(
        commands: Sender<TxCommand>,
        release: impl FnOnce() -> TxCommand + Send + 'static,
    ) -> Hook {
        Some(Box::new(move || {
            commands.send(release()).unwrap();
            thread::sleep(Duration::from_millis(100));
        }))
    }

    fn pure_signal_options(queued: Vec<TxCommand>) -> Options {
        let mut options = Options::new(queued);
        options.pure_signal = true;
        options
    }

    #[test]
    fn prekey_preparation_without_a_release_still_keys_once() {
        // Positive control for the next tests: the same slow PureSignal
        // preparation, no release.
        let mut options = pure_signal_options(vec![arm()]);
        options.during_prekey_feedback =
            Box::new(|_| Some(Box::new(|| thread::sleep(Duration::from_millis(100)))));
        let worker = start_with(options);
        assert!(worker.wait_keyed(), "never keyed");
        assert_eq!(worker.key_calls(), 1);
    }

    #[test]
    fn release_during_puresignal_feedback_preparation_never_keys() {
        let mut options = pure_signal_options(vec![arm()]);
        options.during_prekey_feedback =
            Box::new(|commands| release_then_pause(commands, || TxCommand::Disarm));
        let worker = start_with(options);
        assert!(worker.wait_unkeyed(), "the release was never processed");
        assert_eq!(
            worker.key_calls(),
            0,
            "keyed after a release had been queued"
        );
    }

    #[test]
    fn release_during_puresignal_duc_preparation_never_keys() {
        let mut options = pure_signal_options(vec![arm()]);
        options.during_prekey_duc_specific =
            Box::new(|commands| release_then_pause(commands, || TxCommand::Disarm));
        let worker = start_with(options);
        assert!(worker.wait_unkeyed());
        assert_eq!(worker.key_calls(), 0);
    }

    #[test]
    fn shutdown_during_prekey_preparation_never_keys() {
        let mut options = pure_signal_options(vec![arm()]);
        options.during_prekey_feedback =
            Box::new(|commands| release_then_pause(commands, || TxCommand::Shutdown));
        let worker = start_with(options);
        assert!(worker.wait_unkeyed());
        assert_eq!(worker.key_calls(), 0);
    }

    #[test]
    fn a_closed_command_channel_during_prekey_preparation_never_keys() {
        // The hooks hold the only senders; running the hook closes the channel.
        let mut options = pure_signal_options(vec![arm()]);
        options.keep_sender = false;
        options.during_prekey_feedback = Box::new(|commands| {
            Some(Box::new(move || {
                drop(commands);
                thread::sleep(Duration::from_millis(100));
            }))
        });
        options.during_prekey_duc_specific = Box::new(|commands| {
            drop(commands);
            None
        });
        options.during_arm_setup = Box::new(|commands| {
            drop(commands);
            None
        });
        let worker = start_with(options);
        assert!(worker.wait_unkeyed());
        assert_eq!(worker.key_calls(), 0);
    }

    #[test]
    fn a_new_press_after_a_release_during_prekey_preparation_keys_once() {
        let mut options = pure_signal_options(vec![arm()]);
        options.during_prekey_feedback = Box::new(|commands| {
            Some(Box::new(move || {
                commands.send(TxCommand::Disarm).unwrap();
                commands.send(arm()).unwrap();
                thread::sleep(Duration::from_millis(100));
            }))
        });
        let worker = start_with(options);
        assert!(
            worker.wait_unkeyed(),
            "the cancelled arm must be released first"
        );
        assert!(
            worker.wait_keyed_with_fresh_audio(),
            "the new press never keyed"
        );
        assert_eq!(worker.key_calls(), 1, "only the new press may key");
    }

    #[test]
    fn a_release_behind_more_commands_than_one_check_inspects_never_keys() {
        // Deeper than the cap on what a single check may look at.
        let mut queued = vec![arm()];
        queued.extend((0..MAX_TX_COMMANDS_PER_LOOP * 8).map(|_| filler()));
        queued.push(TxCommand::Disarm);
        let worker = start_with(Options::new(queued));
        assert!(worker.wait_unkeyed());
        assert_eq!(
            worker.key_calls(),
            0,
            "a release hidden behind the backlog was missed"
        );
    }

    #[test]
    fn a_deep_backlog_without_a_release_delays_keying_but_does_not_prevent_it() {
        let mut queued = vec![arm()];
        queued.extend((0..MAX_TX_COMMANDS_PER_LOOP * 8).map(|_| filler()));
        let worker = start_with(Options::new(queued));
        assert!(worker.wait_keyed(), "a backlog starved keying forever");
        assert_eq!(worker.key_calls(), 1);
    }

    fn filler_channel(
        before: usize,
        release: Option<TxCommand>,
        after: usize,
    ) -> (Sender<TxCommand>, Receiver<TxCommand>) {
        let (commands, rx) = mpsc::channel();
        for _ in 0..before {
            commands.send(filler()).unwrap();
        }
        if let Some(release) = release {
            commands.send(release).unwrap();
        }
        for _ in 0..after {
            commands.send(filler()).unwrap();
        }
        (commands, rx)
    }

    fn left_in(rx: &Receiver<TxCommand>) -> usize {
        std::iter::from_fn(|| rx.try_recv().ok()).count()
    }

    #[test]
    fn a_check_stops_at_the_first_release_and_reads_no_further() {
        let (_commands, rx) = filler_channel(10, Some(TxCommand::Disarm), 10_000);
        let mut pending = VecDeque::new();
        assert_eq!(
            cancellation_check(&mut pending, &rx),
            CancellationCheck::Cancelled
        );
        assert_eq!(pending.len(), 11, "it must stop at the release");
        assert_eq!(left_in(&rx), 10_000, "it must not read past the release");
    }

    #[test]
    fn a_check_moves_at_most_the_cap_and_reports_an_undetermined_backlog() {
        let (_commands, rx) = filler_channel(0, None, 10_000);
        let mut pending = VecDeque::new();
        assert_eq!(
            cancellation_check(&mut pending, &rx),
            CancellationCheck::Undetermined
        );
        assert_eq!(pending.len(), MAX_TX_PENDING_COMMANDS);
        assert_eq!(left_in(&rx), 10_000 - MAX_TX_PENDING_COMMANDS);
    }

    #[test]
    fn a_repeated_check_on_a_full_queue_reads_nothing_more() {
        let (_commands, rx) = filler_channel(0, None, 10_000);
        let mut pending = VecDeque::new();
        cancellation_check(&mut pending, &rx);
        assert_eq!(
            cancellation_check(&mut pending, &rx),
            CancellationCheck::Undetermined
        );
        assert_eq!(pending.len(), MAX_TX_PENDING_COMMANDS);
        assert_eq!(left_in(&rx), 10_000 - MAX_TX_PENDING_COMMANDS);
    }

    #[test]
    fn a_short_queue_without_a_release_is_clear_and_is_kept_in_order() {
        let (commands, rx) = filler_channel(5, None, 0);
        commands.send(TxCommand::ModelChanged).unwrap();
        let mut pending = VecDeque::new();
        assert_eq!(
            cancellation_check(&mut pending, &rx),
            CancellationCheck::Clear
        );
        assert_eq!(pending.len(), 6);
        assert!(matches!(pending.back(), Some(TxCommand::ModelChanged)));
        assert_eq!(
            cancellation_check(&mut pending, &rx),
            CancellationCheck::Clear
        );
        assert_eq!(
            pending.len(),
            6,
            "a second check must not duplicate commands"
        );
        // The next batch reads them back, oldest first, then the channel.
        for _ in 0..5 {
            assert!(matches!(
                next_tx_command(&mut pending, &rx),
                Ok(TxCommand::PureSignalReset)
            ));
        }
        assert!(matches!(
            next_tx_command(&mut pending, &rx),
            Ok(TxCommand::ModelChanged)
        ));
        assert!(matches!(
            next_tx_command(&mut pending, &rx),
            Err(TryRecvError::Empty)
        ));
    }

    #[test]
    fn a_release_already_set_aside_is_found_without_touching_the_channel() {
        let (_commands, rx) = filler_channel(0, None, 10_000);
        let mut pending = VecDeque::from([filler(), TxCommand::Disarm]);
        assert_eq!(
            cancellation_check(&mut pending, &rx),
            CancellationCheck::Cancelled
        );
        assert_eq!(left_in(&rx), 10_000);
    }

    #[test]
    fn shutdown_and_a_closed_channel_also_cancel() {
        let (_commands, rx) = filler_channel(3, Some(TxCommand::Shutdown), 0);
        assert_eq!(
            cancellation_check(&mut VecDeque::new(), &rx),
            CancellationCheck::Cancelled
        );
        let (commands, rx) = filler_channel(3, None, 0);
        drop(commands);
        let mut pending = VecDeque::new();
        assert_eq!(
            cancellation_check(&mut pending, &rx),
            CancellationCheck::Cancelled
        );
        assert_eq!(pending.len(), 3, "commands sent before the close are kept");
    }
}
