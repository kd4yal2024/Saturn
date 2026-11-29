//! Phase 2 RX-only Saturn/XDMA DDC capture.
//!
//! This module configures one local Saturn DDC, reads the raw C2H stream, and
//! validates its hardware rate headers and packed 24-bit I/Q framing.  It does
//! not expose an operational client backend and contains no TX DMA path.

use crate::rx_counter_v31;
use crate::thread_wake::Wake;
use crate::xdma::{
    alex_receive_state_word, alex_rx_filter_word, ensure_p2app_inactive, SaturnIdentity, XdmaError,
    XdmaRegisterDevice, ALEX_RX_FILTER_REGISTER, ALEX_TX_FILTER_RX_ANTENNA_REGISTER,
};
use crate::xdma_duc::{
    allowed_cpu_ids, current_scheduler, enable_realtime_fifo, pin_current_thread,
};
use crate::xdma_telemetry::{record_probe_outcome, LatencyHistogram, TelemetryValue};
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::collections::VecDeque;
use std::env;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
#[cfg(feature = "managed-puresignal")]
pub(crate) mod managed_feedback;

const DEFAULT_DDC_DEVICE: &str = "/dev/xdma0_c2h_0";
const DEFAULT_FREQUENCY_HZ: u32 = 14_200_000;
const DEFAULT_CAPTURE_DURATION_MS: u64 = 2_000;
const MIN_CAPTURE_DURATION_MS: u64 = 250;
const MAX_CAPTURE_DURATION_MS: u64 = 10_000;
const ADC_SAMPLE_CLOCK_HZ: u128 = 122_880_000;

pub(crate) const DIRECT_DDC_INDEX: usize = 6;
pub(crate) const DIRECT_DDC_SAMPLE_RATE_KHZ: u32 = 384;
const DIRECT_DDC_RATE_CODE: u32 = 4;
const DDC_RATE_REGISTER: u64 = 0x100C;
const DDC_INPUT_SELECT_REGISTER: u64 = 0x1010;
const DDC6_FREQUENCY_REGISTER: u64 = 0x0018;
const FIFO_RESET_REGISTER: u64 = 0x7000;
const DDC_ALMOST_FULL_REGISTER: u64 = 0x6000;
const DDC_FIFO_MONITOR_REGISTER: u64 = 0x9000;
const DDC_FIFO_MONITOR_THRESHOLD_REGISTER: u64 = 0x9010;
const DDC_FIFO_MONITOR_THRESHOLD_WORDS: u32 = 16_384;
const ADC_ATTENUATION_REGISTER: u64 = 0x2018;
const ADC1_RX_ATTENUATION_MASK: u32 = 0x1f;
const ADC_OVERFLOW_REGISTER: u64 = 0x5000;
const ADC1_PEAK_REGISTER: u64 = 0x5004;
const ADC2_PEAK_REGISTER: u64 = 0x5008;
const ADC_V30_SNAPSHOT_STATUS_REGISTER: u64 = 0x5010;
const ADC_V30_BUILD_ID_REGISTER: u64 = 0x5020;
const ADC_V30_EPISODE_COUNT_BASE: u64 = 0x5024;
const ADC_V30_TOTAL_HIGH_CLOCKS_BASE: u64 = 0x502c;
const ADC_V30_LONGEST_EPISODE_BASE: u64 = 0x5034;
const ADC_V30_LATEST_EPISODE_BASE: u64 = 0x503c;
const ADC_V30_LATEST_PEAK_BASE: u64 = 0x5044;
const ADC_V30_EPISODE_STATE_REGISTER: u64 = 0x504c;
const ADC_V30_CLOCK_HZ_REGISTER: u64 = 0x5050;
const ADC_V30_EXPECTED_BUILD_ID: u32 = 0x5633_3000;
const ADC_V30_SNAPSHOT_RETRY_LIMIT: usize = 3;
const FIFO_V29_SNAPSHOT_CONTROL_REGISTER: u64 = 0x9020;
const FIFO_V29_OCCUPANCY_BASE: u64 = 0x9024;
const FIFO_V29_MINIMUM_BASE: u64 = 0x9034;
const FIFO_V29_MAXIMUM_BASE: u64 = 0x9044;
const FIFO_V29_EVENTS_BASE: u64 = 0x9054;
const FIFO_V29_BUILD_ID_REGISTER: u64 = 0x9064;
const FIFO_V29_EXPECTED_BUILD_ID: u32 = 0x5632_3900;
const FIFO_V29_SNAPSHOT_REQUEST: u32 = 1;
const FIFO_V29_SNAPSHOT_POLL_LIMIT: usize = 50;
const FIFO_V29_SNAPSHOT_POLL_INTERVAL: Duration = Duration::from_micros(100);
const EXTENDED_SNAPSHOT_VALID: u32 = 1 << 31;
const EXTENDED_FIFO_CHANNELS: usize = 4;
const EXTENDED_ADC_CHANNELS: usize = 2;
pub(crate) const DDC_ALMOST_FULL_CHANNELS: usize = 10;
const DDC_FIFO_RESET_BIT: u32 = 1 << 2;
const DDC_STREAM_ENABLE_BIT: u32 = 1 << 30;
const DDC6_ADC_MASK: u32 = 0x3 << (DIRECT_DDC_INDEX * 2);

fn epoch_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

const DMA_ALIGNMENT: usize = 4096;
const DMA_MIN_READ_BYTES: usize = 4096;
const DMA_MIN_READ_BYTES_ENV: &str = "SATURN_BRIDGE_XDMA_RX_MIN_READ_BYTES";
const DMA_MAX_READ_BYTES: usize = 32768;
const FIFO_WORD_BYTES: usize = 8;
const FIFO_POLL_INTERVAL: Duration = Duration::from_micros(250);
const RX_FIFO_POLL_INTERVAL: Duration = Duration::from_micros(500);
const PAUSED_READER_WAIT: Duration = Duration::from_millis(5);
const RX_FIFO_WAIT_ENV: &str = "SATURN_BRIDGE_XDMA_RX_FIFO_WAIT_US";

fn parse_rx_fifo_wait(value: Option<&std::ffi::OsStr>) -> Result<Duration, XdmaError> {
    match value.and_then(|v| v.to_str()) {
        None if value.is_none() => Ok(RX_FIFO_POLL_INTERVAL),
        Some("250") => Ok(FIFO_POLL_INTERVAL),
        Some("500") => Ok(RX_FIFO_POLL_INTERVAL),
        _ => Err(XdmaError::Incompatible(format!(
            "{RX_FIFO_WAIT_ENV} must be 250 or 500 microseconds"
        ))),
    }
}
fn reader_poll_interval(rx_cap: Duration, feedback_active: bool) -> Duration {
    if feedback_active {
        FIFO_POLL_INTERVAL
    } else {
        rx_cap
    }
}
const STARTUP_HOST_DRAIN_MAX_READS: usize = 256;
pub(crate) const RUNTIME_HOST_DRAIN_MAX_READS: usize = 16;
pub(crate) const OPERATIONAL_RX_BUFFER_COUNT: usize = 256;
pub(crate) const OPERATIONAL_RX_BUFFER_BYTES: usize =
    OPERATIONAL_RX_BUFFER_COUNT * DMA_MAX_READ_BYTES;
// The XDMA completion kthread runs at FIFO priority 20 and the direct TX
// producer at 21. The C2H owner does no DSP, network, or filesystem work and
// runs one level above both so an awakened reader can promptly return to its
// blocking DMA service point.
const DIRECT_RX_RT_PRIORITY: i32 = 22;
const READER_START_TIMEOUT: Duration = Duration::from_secs(2);

const RATE_CODES_TO_SAMPLE_WORDS: [usize; 8] = [0, 1, 2, 4, 8, 16, 32, 0];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExtendedTelemetryStatus {
    #[default]
    Unsupported,
    MarkerMismatch,
    Available,
}

impl ExtendedTelemetryStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::MarkerMismatch => "marker_mismatch",
            Self::Available => "available",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FpgaFifoV29Telemetry {
    pub(crate) status: ExtendedTelemetryStatus,
    pub(crate) build_id: u32,
    pub(crate) snapshot_valid: bool,
    pub(crate) snapshot_generation: u16,
    pub(crate) snapshot_timeout_count: u64,
    pub(crate) occupancy_words: [u32; EXTENDED_FIFO_CHANNELS],
    pub(crate) minimum_words: [u32; EXTENDED_FIFO_CHANNELS],
    pub(crate) maximum_words: [u32; EXTENDED_FIFO_CHANNELS],
    pub(crate) event_transitions: [u32; EXTENDED_FIFO_CHANNELS],
}

impl FpgaFifoV29Telemetry {
    pub(crate) fn available(&self) -> bool {
        self.status == ExtendedTelemetryStatus::Available
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FpgaAdcV30ChannelTelemetry {
    pub(crate) episode_count: u32,
    pub(crate) total_high_clocks: u32,
    pub(crate) longest_episode_clocks: u32,
    pub(crate) latest_episode_clocks: u32,
    pub(crate) latest_episode_peak: u32,
    pub(crate) episode_active: bool,
    pub(crate) episode_valid: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FpgaAdcV30Telemetry {
    pub(crate) status: ExtendedTelemetryStatus,
    pub(crate) build_id: u32,
    pub(crate) snapshot_valid: bool,
    pub(crate) snapshot_generation: u16,
    pub(crate) snapshot_retry_failure_count: u64,
    pub(crate) clock_hz: u32,
    pub(crate) channels: [FpgaAdcV30ChannelTelemetry; EXTENDED_ADC_CHANNELS],
}

impl FpgaAdcV30Telemetry {
    pub(crate) fn available(&self) -> bool {
        self.status == ExtendedTelemetryStatus::Available
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PerDdcAlmostFullStatus {
    #[default]
    NotSampled,
    Ok,
    ReadError,
}

impl PerDdcAlmostFullStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::NotSampled => "not_sampled",
            Self::Ok => "ok",
            Self::ReadError => "read_error",
        }
    }
}

/// The 0x6000 latch is read-to-clear. Each bit records activity at least once
/// since the previous successful read, not an exact number of FPGA pulses.
#[derive(Clone, Debug, Default)]
pub(crate) struct PerDdcAlmostFullTelemetry {
    pub(crate) status: PerDdcAlmostFullStatus,
    pub(crate) last_mask: Option<u32>,
    pub(crate) startup_status: PerDdcAlmostFullStatus,
    pub(crate) startup_mask: Option<u32>,
    pub(crate) startup_sampled_at_ms: Option<u64>,
    pub(crate) startup_fifo_reset_completed_at_ms: Option<u64>,
    pub(crate) startup_after_fifo_reset_us: Option<u64>,
    pub(crate) startup_after_enable_us: Option<u64>,
    pub(crate) successful_reads: u64,
    pub(crate) read_failures: u64,
    pub(crate) observations: [u64; DDC_ALMOST_FULL_CHANNELS],
}

impl PerDdcAlmostFullTelemetry {
    fn observe_startup_read(
        &mut self,
        result: Result<u32, XdmaError>,
        sampled_at_ms: u64,
        fifo_reset_completed_at_ms: u64,
        after_fifo_reset_us: u64,
        after_enable_us: u64,
    ) -> Result<(), XdmaError> {
        self.startup_sampled_at_ms = Some(sampled_at_ms);
        self.startup_fifo_reset_completed_at_ms = Some(fifo_reset_completed_at_ms);
        self.startup_after_fifo_reset_us = Some(after_fifo_reset_us);
        self.startup_after_enable_us = Some(after_enable_us);
        match result {
            Ok(mask) => {
                self.startup_status = PerDdcAlmostFullStatus::Ok;
                self.startup_mask = Some(mask);
                Ok(())
            }
            Err(error) => {
                self.startup_status = PerDdcAlmostFullStatus::ReadError;
                self.startup_mask = None;
                self.read_failures = self.read_failures.saturating_add(1);
                Err(error)
            }
        }
    }

    fn observe_read(&mut self, result: Result<u32, XdmaError>) -> Result<(), XdmaError> {
        match result {
            Ok(mask) => {
                self.status = PerDdcAlmostFullStatus::Ok;
                self.last_mask = Some(mask);
                self.successful_reads = self.successful_reads.saturating_add(1);
                for (ddc, observations) in self.observations.iter_mut().enumerate() {
                    *observations =
                        observations.saturating_add(u64::from(mask & (1u32 << ddc) != 0));
                }
                Ok(())
            }
            Err(error) => {
                self.status = PerDdcAlmostFullStatus::ReadError;
                self.last_mask = None;
                self.read_failures = self.read_failures.saturating_add(1);
                Err(error)
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct RxProbeConfig {
    frequency_hz: u32,
    duration: Duration,
}

impl RxProbeConfig {
    fn from_env() -> Result<Self, XdmaError> {
        let frequency_hz =
            parse_env_u32("SATURN_BRIDGE_XDMA_RX_FREQUENCY_HZ", DEFAULT_FREQUENCY_HZ)?;
        if frequency_hz > (ADC_SAMPLE_CLOCK_HZ as u32 / 2) {
            return Err(XdmaError::Incompatible(format!(
                "direct XDMA RX frequency {frequency_hz} Hz exceeds the 61.44 MHz Nyquist limit"
            )));
        }

        let duration_ms = parse_env_u64(
            "SATURN_BRIDGE_XDMA_RX_DURATION_MS",
            DEFAULT_CAPTURE_DURATION_MS,
        )?;
        if !(MIN_CAPTURE_DURATION_MS..=MAX_CAPTURE_DURATION_MS).contains(&duration_ms) {
            return Err(XdmaError::Incompatible(format!(
                "direct XDMA RX duration {duration_ms} ms is outside the supported {MIN_CAPTURE_DURATION_MS}..={MAX_CAPTURE_DURATION_MS} ms range"
            )));
        }

        Ok(Self {
            frequency_hz,
            duration: Duration::from_millis(duration_ms),
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct FifoSnapshot {
    depth_words: usize,
    overflow: bool,
    over_threshold: bool,
    seen_empty: bool,
}

impl FifoSnapshot {
    fn decode(value: u32) -> Self {
        Self {
            depth_words: (value & 0xffff) as usize,
            overflow: (value & (1 << 31)) != 0,
            over_threshold: (value & (1 << 30)) != 0,
            seen_empty: (value & (1 << 29)) != 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FifoStatusPolicy {
    Legacy,
    V29,
}

impl FifoStatusPolicy {
    fn for_identity(identity: &SaturnIdentity) -> Self {
        // V29 exported almost-full on bit 31 and an empty observation on bit
        // 29. V30 deliberately restores the V27 legacy read-to-clear contract,
        // so the exception must never be applied as an open-ended >=29 rule.
        if identity.firmware_major == 1 && identity.firmware_minor == 29 {
            Self::V29
        } else {
            Self::Legacy
        }
    }
}

#[cfg(test)]
fn fifo_has_recoverable_high_water(snapshot: FifoSnapshot, policy: FifoStatusPolicy) -> bool {
    snapshot.over_threshold || (policy == FifoStatusPolicy::V29 && snapshot.overflow)
}

#[cfg(test)]
fn fifo_requires_drain(snapshot: FifoSnapshot, policy: FifoStatusPolicy) -> bool {
    snapshot.depth_words != 0 && fifo_has_recoverable_high_water(snapshot, policy)
}

#[cfg(test)]
fn startup_high_water_separately_accounted(
    snapshot: FifoSnapshot,
    allowed: bool,
    policy: FifoStatusPolicy,
) -> bool {
    allowed
        && fifo_has_recoverable_high_water(snapshot, policy)
        && !fifo_has_hard_fault(snapshot, policy)
}

fn fifo_has_hard_fault(snapshot: FifoSnapshot, policy: FifoStatusPolicy) -> bool {
    match policy {
        // Bit 29 is a latched "seen empty" state, not a DMA underflow.
        // On V30/V31 the FIFO overflow input is tied low by the FPGA design;
        // retain the legacy bit-31 guard for older images that drive it.
        FifoStatusPolicy::Legacy => snapshot.overflow,
        FifoStatusPolicy::V29 => false,
    }
}

fn configure_fifo_monitor_threshold(device: &XdmaRegisterDevice) -> Result<u32, XdmaError> {
    // P2 also programs the DDC channel to its 16,384-word depth. Leaving the
    // reset value (zero) makes threshold sticky and suppresses seen-empty in
    // the monitor's threshold-first RTL branch.
    device.write_register(
        DDC_FIFO_MONITOR_THRESHOLD_REGISTER,
        DDC_FIFO_MONITOR_THRESHOLD_WORDS,
    )?;
    let readback = device.read_register(DDC_FIFO_MONITOR_THRESHOLD_REGISTER)?;
    if readback & 0xffff != DDC_FIFO_MONITOR_THRESHOLD_WORDS {
        return Err(XdmaError::Incompatible(format!(
            "direct XDMA RX FIFO monitor threshold readback was {readback:#010x}, expected {DDC_FIFO_MONITOR_THRESHOLD_WORDS} words"
        )));
    }
    Ok(readback & 0xffff)
}

#[derive(Clone, Copy, Debug)]
struct HostPoolDrop {
    at: Instant,
    next_read_sequence: u64,
    bytes: usize,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RxCaptureStats {
    pub(crate) fifo_polls: u64,
    pub(crate) dma_reads: u64,
    pub(crate) dma_bytes: u64,
    pub(crate) frames: u64,
    pub(crate) samples: u64,
    pub(crate) header_resyncs: u64,
    pub(crate) header_errors: u64,
    pub(crate) fifo_depth_hwm: usize,
    /// V29 bit-31/almost-full observations recovered by draining C2H.
    pub(crate) fifo_almost_full: u64,
    /// Bit-29 "seen empty" latch observations, including startup. The
    /// current depth can have recovered by the time this latch is read.
    pub(crate) fifo_empty_observations: u64,
    pub(crate) fifo_overflows: u64,
    pub(crate) fifo_over_threshold: u64,
    pub(crate) fifo_underflows: u64,
    pub(crate) fifo_startup_underflow: bool,
    pub(crate) fifo_startup_empty_observations: u64,
    pub(crate) fifo_startup_over_threshold: u64,
    /// Raw C2H buffers discarded to keep the FPGA drained when the downstream
    /// parser/DSP/publication stage falls behind.
    pub(crate) host_buffer_drops: u64,
    pub(crate) host_buffer_drop_bytes: u64,
    first_host_drop: Option<HostPoolDrop>,
    first_dma_completion: Option<Instant>,
    /// Sequence gaps observed by the parser after one or more buffer drops.
    pub(crate) host_discontinuities: u64,
    pub(crate) host_ring_depth_hwm: usize,
    pub(crate) host_pool_starvations: u64,
    pub(crate) dma_min_read_bytes: usize,
    pub(crate) dma_read_latency: LatencyHistogram,
    /// Successful C2H completion to next successful completion, including
    /// polling, scheduling, and time waiting for a minimum-sized block.
    pub(crate) dma_completion_gap: LatencyHistogram,
    pub(crate) host_queue_age: LatencyHistogram,
    pub(crate) parser_latency: LatencyHistogram,
    power_sum: f64,
    power_samples: u64,
    peak: f32,
}

impl RxCaptureStats {
    fn observe_host_drop(&mut self, bytes: usize, next_read_sequence: u64, at: Instant) {
        self.host_buffer_drops += 1;
        self.host_buffer_drop_bytes += bytes as u64;
        self.first_host_drop.get_or_insert(HostPoolDrop {
            at,
            next_read_sequence,
            bytes,
        });
    }

    fn observe_fifo(&mut self, snapshot: FifoSnapshot, policy: FifoStatusPolicy) {
        self.fifo_polls = self.fifo_polls.saturating_add(1);
        self.fifo_depth_hwm = self.fifo_depth_hwm.max(snapshot.depth_words);
        self.fifo_empty_observations = self
            .fifo_empty_observations
            .saturating_add(u64::from(snapshot.seen_empty));
        if policy == FifoStatusPolicy::V29 {
            self.fifo_almost_full += u64::from(snapshot.overflow);
        } else {
            self.fifo_overflows += u64::from(snapshot.overflow);
        }
        self.fifo_over_threshold += u64::from(snapshot.over_threshold);
    }

    fn observe_startup_fifo(&mut self, snapshot: FifoSnapshot, policy: FifoStatusPolicy) {
        self.fifo_depth_hwm = self.fifo_depth_hwm.max(snapshot.depth_words);
        self.fifo_startup_over_threshold += u64::from(snapshot.over_threshold);
        self.fifo_startup_empty_observations += u64::from(snapshot.seen_empty);
        self.fifo_empty_observations += u64::from(snapshot.seen_empty);
        if policy == FifoStatusPolicy::V29 {
            self.fifo_almost_full += u64::from(snapshot.overflow);
        } else {
            self.fifo_overflows += u64::from(snapshot.overflow);
        }
    }

    fn rms_dbfs(&self) -> f32 {
        if self.power_samples == 0 {
            return -200.0;
        }
        let mean_power = (self.power_sum / self.power_samples as f64).max(1.0e-20);
        (10.0 * mean_power.log10()) as f32
    }
}

struct DdcStreamParser {
    pending: Vec<u8>,
    expected_rate_word: u32,
    synchronized: bool,
    stats: RxCaptureStats,
}

impl DdcStreamParser {
    fn new(expected_rate_word: u32) -> Self {
        Self {
            pending: Vec::with_capacity(DMA_MAX_READ_BYTES * 2),
            expected_rate_word,
            synchronized: false,
            stats: RxCaptureStats::default(),
        }
    }

    fn feed(&mut self, bytes: &[u8], iq_samples: &mut Vec<f32>) -> Result<(), XdmaError> {
        self.feed_inner(bytes, Some(iq_samples))
    }

    fn feed_discard(&mut self, bytes: &[u8]) -> Result<(), XdmaError> {
        self.feed_inner(bytes, None)
    }

    fn feed_inner(
        &mut self,
        bytes: &[u8],
        mut iq_samples: Option<&mut Vec<f32>>,
    ) -> Result<(), XdmaError> {
        if !bytes.len().is_multiple_of(FIFO_WORD_BYTES) {
            return Err(XdmaError::Incompatible(format!(
                "DDC DMA read length {} is not a multiple of {FIFO_WORD_BYTES}",
                bytes.len()
            )));
        }
        self.pending.extend_from_slice(bytes);
        // Walk the DMA block in place. Compact only once, including on error,
        // so larger catch-up reads do not repeatedly move the same tail.
        let mut consumed = 0;
        let result = (|| loop {
            if !self.synchronized {
                let remaining = &self.pending[consumed..];
                let Some(offset) = find_rate_header(remaining, self.expected_rate_word) else {
                    let retain = remaining.len().min(FIFO_WORD_BYTES);
                    if remaining.len() > retain {
                        consumed += remaining.len() - retain;
                        self.stats.header_resyncs += 1;
                    }
                    return Ok(());
                };
                if offset != 0 {
                    consumed += offset;
                    self.stats.header_resyncs += 1;
                }
                self.synchronized = true;
            }

            let remaining = &self.pending[consumed..];
            if remaining.len() < FIFO_WORD_BYTES {
                return Ok(());
            }
            let rate_word = u32::from_le_bytes(remaining[0..4].try_into().unwrap());
            if remaining[7] != 0x80 || rate_word != self.expected_rate_word {
                self.stats.header_errors += 1;
                return Err(XdmaError::Incompatible(format!(
                    "DDC stream framing error after synchronization: header=0x{:02x} rate=0x{rate_word:08x} expected_rate=0x{:08x}",
                    remaining[7], self.expected_rate_word
                )));
            }

            let counts = analyse_rate_word(rate_word)?;
            let frame_words: usize = counts.iter().sum();
            if counts[DIRECT_DDC_INDEX] != direct_ddc_sample_words()
                || counts
                    .iter()
                    .enumerate()
                    .any(|(index, count)| index != DIRECT_DDC_INDEX && *count != 0)
            {
                return Err(XdmaError::Incompatible(format!(
                    "unexpected direct DDC rate layout 0x{rate_word:08x}: {counts:?}"
                )));
            }
            let frame_bytes = (frame_words + 1) * FIFO_WORD_BYTES;
            if remaining.len() < frame_bytes {
                return Ok(());
            }

            let sample_bytes = &remaining[FIFO_WORD_BYTES..frame_bytes];
            let sample_count = sample_bytes.len() / FIFO_WORD_BYTES;
            if let Some(output) = iq_samples.as_deref_mut() {
                for sample_word in sample_bytes.chunks_exact(FIFO_WORD_BYTES) {
                    let i = signed_24_be(&sample_word[0..3]) as f32 / 8_388_608.0;
                    let q = signed_24_be(&sample_word[3..6]) as f32 / 8_388_608.0;
                    output.push(i);
                    output.push(q);
                    self.stats.power_sum += ((i * i + q * q) * 0.5) as f64;
                    self.stats.peak = self.stats.peak.max(i.abs()).max(q.abs());
                    self.stats.power_samples += 1;
                }
            }
            self.stats.samples += sample_count as u64;
            self.stats.frames += 1;
            consumed += frame_bytes;
        })();
        self.pending.drain(..consumed);
        result
    }

    fn mark_host_discontinuity(&mut self) {
        self.pending.clear();
        self.synchronized = false;
        self.stats.host_discontinuities += 1;
    }
}

pub(crate) struct AlignedBuffer {
    ptr: NonNull<u8>,
    len: usize,
    layout: Layout,
    locked: bool,
}

// The allocation is exclusively owned, contains no borrowed data, and all
// access requires a Rust borrow of the AlignedBuffer. Moving ownership to the
// dedicated TX worker is therefore equivalent to moving a Vec<u8>.
unsafe impl Send for AlignedBuffer {}

impl AlignedBuffer {
    pub(crate) fn new(len: usize) -> Result<Self, XdmaError> {
        let layout = Layout::from_size_align(len, DMA_ALIGNMENT).map_err(|error| {
            XdmaError::Incompatible(format!("invalid aligned DMA buffer layout: {error}"))
        })?;
        // SAFETY: layout has a non-zero size and a power-of-two alignment.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).ok_or_else(|| XdmaError::Io {
            action: "could not allocate aligned XDMA receive buffer",
            source: io::Error::from(io::ErrorKind::OutOfMemory),
        })?;
        Ok(Self {
            ptr,
            len,
            layout,
            locked: false,
        })
    }

    pub(crate) fn lock_memory(&mut self) -> Result<(), XdmaError> {
        // SAFETY: ptr owns `self.len` readable and writable bytes. mlock does
        // not change Rust aliasing and remains in effect until munlock/drop.
        let result = unsafe { libc::mlock(self.ptr.as_ptr().cast(), self.len) };
        if result != 0 {
            return Err(XdmaError::Io {
                action: "could not lock aligned XDMA buffer in memory",
                source: io::Error::last_os_error(),
            });
        }
        self.locked = true;
        Ok(())
    }

    pub(crate) fn as_mut_slice(&mut self, len: usize) -> &mut [u8] {
        assert!(len <= self.len);
        // SAFETY: ptr owns `self.len` initialized bytes for this object's
        // lifetime, and the mutable borrow prevents aliasing.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), len) }
    }

    pub(crate) fn as_slice(&self, len: usize) -> &[u8] {
        assert!(len <= self.len);
        // SAFETY: ptr owns `self.len` initialized bytes for this object's
        // lifetime, and this immutable borrow does not permit mutation.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), len) }
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        if self.locked {
            // SAFETY: the same live allocation was successfully locked and is
            // not freed until after this call.
            unsafe {
                libc::munlock(self.ptr.as_ptr().cast(), self.len);
            }
        }
        // SAFETY: ptr was allocated with this exact layout and is freed once.
        unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

struct FilledRxBuffer {
    buffer: AlignedBuffer,
    len: usize,
    sequence: u64,
    completed_at: Instant,
    observed_at: Instant,
    #[cfg(feature = "managed-puresignal")]
    feedback_scope: Option<crate::tx_thread::feedback_owner::Scope>,
    #[cfg(feature = "managed-puresignal")]
    host_loss_before: bool,
}

struct OperationalRxBufferPoolState {
    free: Vec<AlignedBuffer>,
    ready: VecDeque<FilledRxBuffer>,
}

/// Fixed-capacity ownership ring between the hardware reader and the
/// parser/DSP stage. The producer can reclaim the oldest unread buffer when
/// necessary, which keeps C2H moving without allocating under load.
struct OperationalRxBufferPool {
    state: Mutex<OperationalRxBufferPoolState>,
}

impl OperationalRxBufferPool {
    fn new(buffer_count: usize, lock_memory: bool) -> Result<Self, XdmaError> {
        let mut free = Vec::with_capacity(buffer_count);
        for _ in 0..buffer_count {
            let mut buffer = AlignedBuffer::new(DMA_MAX_READ_BYTES)?;
            if lock_memory {
                buffer.lock_memory()?;
            }
            free.push(buffer);
        }
        Ok(Self {
            state: Mutex::new(OperationalRxBufferPoolState {
                free,
                ready: VecDeque::with_capacity(buffer_count),
            }),
        })
    }

    /// Obtain storage without waiting for the downstream consumer. If all
    /// free buffers are occupied, reclaim the oldest unread buffer and report
    /// the number of bytes discarded.
    fn acquire_for_reader(&self) -> Option<(AlignedBuffer, usize)> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(buffer) = state.free.pop() {
            return Some((buffer, 0));
        }
        state
            .ready
            .pop_front()
            .map(|dropped| (dropped.buffer, dropped.len))
    }

    fn publish(&self, filled: FilledRxBuffer) -> usize {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.ready.push_back(filled);
        state.ready.len()
    }

    fn try_take_ready(&self) -> Option<FilledRxBuffer> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ready
            .pop_front()
    }

    fn recycle(&self, buffer: AlignedBuffer) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .free
            .push(buffer);
    }

    fn ready_len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ready
            .len()
    }
    #[cfg(feature = "managed-puresignal")]
    fn clear_ready(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        while let Some(filled) = state.ready.pop_front() {
            state.free.push(filled.buffer);
        }
    }
}

fn configure_operational_reader_scheduling() -> Result<(usize, &'static str, i32), XdmaError> {
    let cpus = allowed_cpu_ids()?;
    let cpu = cpus
        .iter()
        .rev()
        .nth(1)
        .or_else(|| cpus.last())
        .copied()
        .ok_or_else(|| XdmaError::Incompatible("no CPU is available for direct XDMA RX".into()))?;
    pin_current_thread(cpu)?;
    enable_realtime_fifo(DIRECT_RX_RT_PRIORITY)?;
    let (policy, priority) = current_scheduler()?;
    if policy != "fifo" || priority != DIRECT_RX_RT_PRIORITY {
        return Err(XdmaError::Incompatible(format!(
            "direct XDMA RX scheduler verification failed: policy={policy} priority={priority} expected=fifo/{DIRECT_RX_RT_PRIORITY}"
        )));
    }
    Ok((cpu, policy, priority))
}

fn run_operational_reader(
    registers: XdmaRegisterDevice,
    dma: File,
    fifo_policy: FifoStatusPolicy,
    min_read_bytes: usize,
    pool: Arc<OperationalRxBufferPool>,
    stats: Arc<Mutex<RxCaptureStats>>,
    stop: Arc<AtomicBool>,
    wake: Arc<Wake>,
    rx_poll_interval: Duration,
    #[cfg(feature = "managed-puresignal")] gate: Arc<managed_feedback::ReaderGate>,
) -> Result<(), XdmaError> {
    wake.register_current();
    let mut sequence = 0u64;
    let mut last_completion = None;
    while !stop.load(Ordering::Relaxed) {
        #[cfg(feature = "managed-puresignal")]
        if gate.service_pause() {
            wake.wait(PAUSED_READER_WAIT);
            continue;
        }
        // This non-owning register handle reads only 0x9000. It does not share
        // the control/snapshot mutex, and does not perform RF cleanup on drop.
        let fifo_value = registers.read_register(DDC_FIFO_MONITOR_REGISTER)?;
        let fifo = FifoSnapshot::decode(fifo_value);
        {
            let mut reader_stats = stats
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            reader_stats.observe_fifo(fifo, fifo_policy);
        }
        if fifo_has_hard_fault(fifo, fifo_policy) {
            return Err(XdmaError::Incompatible(format!(
                "operational XDMA RX FIFO fault: depth={} overflow={} threshold={} seen_empty={}",
                fifo.depth_words,
                u8::from(fifo.overflow),
                u8::from(fifo.over_threshold),
                u8::from(fifo.seen_empty)
            )));
        }
        let read_bytes = dma_read_size_for_min(fifo.depth_words, min_read_bytes);
        if read_bytes == 0 {
            #[cfg(feature = "managed-puresignal")]
            let feedback_active = gate.feedback_active();
            #[cfg(not(feature = "managed-puresignal"))]
            let feedback_active = false;
            wake.wait(reader_poll_interval(rx_poll_interval, feedback_active));
            continue;
        }

        let Some((mut buffer, dropped_bytes)) = pool.acquire_for_reader() else {
            // The synchronous consumer owns at most one buffer, so this is an
            // invariant fallback rather than normal flow. Yield briefly and
            // retry instead of turning a bookkeeping bug into a masked reader
            // panic.
            stats
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .host_pool_starvations += 1;
            thread::sleep(Duration::from_micros(50));
            continue;
        };
        if dropped_bytes != 0 {
            stats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .observe_host_drop(dropped_bytes, sequence, Instant::now());
        }
        let target = buffer.as_mut_slice(read_bytes);
        let read_started = Instant::now();
        #[cfg(feature = "managed-puresignal")]
        let feedback_scope = gate.scope();
        let read = dma.read_at(target, 0).map_err(|source| XdmaError::Io {
            action: "could not read operational XDMA DDC receive stream",
            source,
        })?;
        let completed_at = Instant::now();
        if read != read_bytes {
            return Err(XdmaError::Io {
                action: "operational XDMA DDC receive stream returned a short read",
                source: io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("read {read} of {read_bytes} bytes"),
                ),
            });
        }
        let ring_depth = pool.publish(FilledRxBuffer {
            buffer,
            len: read,
            sequence,
            completed_at,
            observed_at: read_started,
            #[cfg(feature = "managed-puresignal")]
            feedback_scope,
            #[cfg(feature = "managed-puresignal")]
            host_loss_before: dropped_bytes != 0,
        });
        sequence = sequence.wrapping_add(1);
        let mut reader_stats = stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reader_stats
            .first_dma_completion
            .get_or_insert(completed_at);
        reader_stats.dma_reads += 1;
        reader_stats.dma_bytes += read as u64;
        reader_stats
            .dma_read_latency
            .record(completed_at.duration_since(read_started));
        if let Some(previous) = last_completion {
            reader_stats
                .dma_completion_gap
                .record(completed_at.duration_since(previous));
        }
        last_completion = Some(completed_at);
        reader_stats.host_ring_depth_hwm = reader_stats.host_ring_depth_hwm.max(ring_depth);
    }
    Ok(())
}

fn spawn_operational_reader(
    registers: XdmaRegisterDevice,
    dma: File,
    fifo_policy: FifoStatusPolicy,
    min_read_bytes: usize,
    pool: Arc<OperationalRxBufferPool>,
    stats: Arc<Mutex<RxCaptureStats>>,
    stop: Arc<AtomicBool>,
    wake: Arc<Wake>,
    rx_poll_interval: Duration,
    #[cfg(feature = "managed-puresignal")] gate: Arc<managed_feedback::ReaderGate>,
) -> Result<(JoinHandle<()>, Receiver<Result<(), XdmaError>>), XdmaError> {
    let (startup_tx, startup_rx) = mpsc::sync_channel(1);
    let (result_tx, result_rx) = mpsc::sync_channel(1);
    let thread_stop = stop.clone();
    let thread_wake = wake.clone();
    let worker = thread::Builder::new()
        .name("saturn-xdma-rx".into())
        .spawn(move || match configure_operational_reader_scheduling() {
            Ok((cpu, policy, priority)) => {
                let _ = startup_tx.send(Ok((cpu, policy, priority)));
                let result = run_operational_reader(
                    registers,
                    dma,
                    fifo_policy,
                    min_read_bytes,
                    pool,
                    stats,
                    thread_stop,
                    thread_wake,
                    rx_poll_interval,
                    #[cfg(feature = "managed-puresignal")]
                    gate,
                );
                let _ = result_tx.send(result);
            }
            Err(error) => {
                let message = error.to_string();
                let _ = startup_tx.send(Err(message));
                let _ = result_tx.send(Err(error));
            }
        })
        .map_err(|source| XdmaError::Io {
            action: "could not spawn direct XDMA RX reader thread",
            source,
        })?;

    match startup_rx.recv_timeout(READER_START_TIMEOUT) {
        Ok(Ok((cpu, policy, priority))) => {
            println!(
                "saturn-bridge: XDMA RX reader scheduling cpu={cpu} policy={policy} priority={priority} buffers={OPERATIONAL_RX_BUFFER_COUNT} locked_bytes={OPERATIONAL_RX_BUFFER_BYTES} min_read_bytes={min_read_bytes}"
            );
            Ok((worker, result_rx))
        }
        Ok(Err(message)) => {
            let _ = worker.join();
            match result_rx.recv() {
                Ok(Err(error)) => Err(error),
                _ => Err(XdmaError::Incompatible(message)),
            }
        }
        Err(RecvTimeoutError::Timeout) => {
            stop.store(true, Ordering::SeqCst);
            wake.notify();
            let _ = worker.join();
            Err(XdmaError::Incompatible(
                "timed out configuring direct XDMA RX reader scheduling".into(),
            ))
        }
        Err(RecvTimeoutError::Disconnected) => {
            stop.store(true, Ordering::SeqCst);
            let _ = worker.join();
            Err(XdmaError::Incompatible(
                "direct XDMA RX reader exited before reporting scheduling readiness".into(),
            ))
        }
    }
}

struct RxDdcSession<'a> {
    registers: &'a mut XdmaRegisterDevice,
    dma: File,
    fifo_policy: FifoStatusPolicy,
    stopped: bool,
}

impl<'a> RxDdcSession<'a> {
    fn start(
        registers: &'a mut XdmaRegisterDevice,
        dma_path: &Path,
        frequency_hz: u32,
        fifo_policy: FifoStatusPolicy,
    ) -> Result<Self, XdmaError> {
        let dma = OpenOptions::new()
            .read(true)
            .open(dma_path)
            .map_err(|source| XdmaError::Io {
                action: "could not open XDMA DDC receive device",
                source,
            })?;
        let mut session = Self {
            registers,
            dma,
            fifo_policy,
            stopped: false,
        };
        if let Err(error) = session.configure(frequency_hz) {
            let _ = session.stop();
            return Err(error);
        }
        Ok(session)
    }

    fn configure(&mut self, frequency_hz: u32) -> Result<(), XdmaError> {
        self.disable_stream()?;
        thread::sleep(Duration::from_millis(1));
        self.reset_fifo()?;
        // P2_app calls SetByteSwapping(true) before enabling its streams. Do
        // not inherit this global FPGA setting: after a cold boot it is clear,
        // and decoding those local-order 24-bit samples as network order
        // produces near-full-scale noise with no recoverable stations.
        self.registers.enable_network_byte_order()?;
        configure_fifo_monitor_threshold(self.registers)?;
        // Clear prior-owner sticky monitor observations before this probe.
        self.registers.read_register(DDC_FIFO_MONITOR_REGISTER)?;
        self.registers
            .write_register(DDC_RATE_REGISTER, direct_ddc_rate_word())?;
        self.registers.write_register(
            DDC6_FREQUENCY_REGISTER,
            frequency_to_phase_word(frequency_hz),
        )?;
        self.registers.update_register(
            DDC_INPUT_SELECT_REGISTER,
            |value| (value & !DDC6_ADC_MASK) | DDC_STREAM_ENABLE_BIT,
            "could not route ADC1 and enable direct DDC stream",
        )?;
        Ok(())
    }

    fn capture(&mut self, duration: Duration) -> Result<RxCaptureStats, XdmaError> {
        let mut aligned = AlignedBuffer::new(DMA_MAX_READ_BYTES)?;
        let mut parser = DdcStreamParser::new(direct_ddc_rate_word());
        let mut discarded_iq = Vec::with_capacity(DMA_MAX_READ_BYTES / FIFO_WORD_BYTES * 2);
        // Preserve startup's "seen empty" observation separately from
        // runtime polls. It is not evidence of a failed DMA read.
        thread::sleep(Duration::from_millis(1));
        let startup_fifo =
            FifoSnapshot::decode(self.registers.read_register(DDC_FIFO_MONITOR_REGISTER)?);
        parser
            .stats
            .observe_startup_fifo(startup_fifo, self.fifo_policy);
        let started = Instant::now();
        let deadline = started + duration;

        while Instant::now() < deadline {
            let fifo =
                FifoSnapshot::decode(self.registers.read_register(DDC_FIFO_MONITOR_REGISTER)?);
            parser.stats.observe_fifo(fifo, self.fifo_policy);
            let read_bytes = dma_read_size(fifo.depth_words);
            if read_bytes == 0 {
                thread::sleep(FIFO_POLL_INTERVAL);
                continue;
            }

            let target = aligned.as_mut_slice(read_bytes);
            let read = self
                .dma
                .read_at(target, 0)
                .map_err(|source| XdmaError::Io {
                    action: "could not read XDMA DDC receive stream",
                    source,
                })?;
            if read != read_bytes {
                return Err(XdmaError::Io {
                    action: "XDMA DDC receive stream returned a short read",
                    source: io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("read {read} of {read_bytes} bytes"),
                    ),
                });
            }
            parser.stats.dma_reads += 1;
            parser.stats.dma_bytes += read as u64;
            discarded_iq.clear();
            parser.feed(&target[..read], &mut discarded_iq)?;
        }

        if parser.stats.frames == 0 || parser.stats.samples == 0 {
            return Err(XdmaError::Incompatible(
                "direct XDMA RX capture completed without any valid DDC frames".into(),
            ));
        }
        Ok(parser.stats)
    }

    fn disable_stream(&self) -> Result<(), XdmaError> {
        self.registers.update_register(
            DDC_INPUT_SELECT_REGISTER,
            |value| value & !DDC_STREAM_ENABLE_BIT,
            "could not disable direct DDC stream",
        )
    }

    fn reset_fifo(&self) -> Result<(), XdmaError> {
        self.registers.update_register(
            FIFO_RESET_REGISTER,
            |value| value & !DDC_FIFO_RESET_BIT,
            "could not assert direct DDC FIFO reset",
        )?;
        self.registers.update_register(
            FIFO_RESET_REGISTER,
            |value| value | DDC_FIFO_RESET_BIT,
            "could not release direct DDC FIFO reset",
        )
    }

    fn stop(&mut self) -> Result<(), XdmaError> {
        if self.stopped {
            return Ok(());
        }
        let disable = self.disable_stream();
        thread::sleep(Duration::from_millis(1));
        let clear_rates = self.registers.write_register(DDC_RATE_REGISTER, 0);
        let reset = self.reset_fifo();
        let result = disable.and(clear_rates).and(reset);
        self.stopped = result.is_ok();
        result
    }
}

impl Drop for RxDdcSession<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("saturn-bridge: XDMA RX emergency cleanup failed: {error}");
        }
    }
}

fn probe_fifo_v29_telemetry(
    registers: &XdmaRegisterDevice,
    firmware_minor: u16,
) -> Result<FpgaFifoV29Telemetry, XdmaError> {
    let mut telemetry = FpgaFifoV29Telemetry::default();
    if firmware_minor < 29 {
        return Ok(telemetry);
    }
    telemetry.build_id = registers.read_register(FIFO_V29_BUILD_ID_REGISTER)?;
    telemetry.status = if telemetry.build_id == FIFO_V29_EXPECTED_BUILD_ID {
        ExtendedTelemetryStatus::Available
    } else {
        ExtendedTelemetryStatus::MarkerMismatch
    };
    Ok(telemetry)
}

fn sample_fifo_v29_telemetry(
    registers: &XdmaRegisterDevice,
    telemetry: &mut FpgaFifoV29Telemetry,
) -> Result<(), XdmaError> {
    if !telemetry.available() {
        return Ok(());
    }
    let before = registers.read_register(FIFO_V29_SNAPSHOT_CONTROL_REGISTER)?;
    let before_generation = before as u16;
    registers.write_register(
        FIFO_V29_SNAPSHOT_CONTROL_REGISTER,
        FIFO_V29_SNAPSHOT_REQUEST,
    )?;
    for poll in 0..FIFO_V29_SNAPSHOT_POLL_LIMIT {
        let status = registers.read_register(FIFO_V29_SNAPSHOT_CONTROL_REGISTER)?;
        let generation = status as u16;
        if status & EXTENDED_SNAPSHOT_VALID != 0 && generation != before_generation {
            for channel in 0..EXTENDED_FIFO_CHANNELS {
                let offset = (channel * 4) as u64;
                telemetry.occupancy_words[channel] =
                    registers.read_register(FIFO_V29_OCCUPANCY_BASE + offset)?;
                telemetry.minimum_words[channel] =
                    registers.read_register(FIFO_V29_MINIMUM_BASE + offset)?;
                telemetry.maximum_words[channel] =
                    registers.read_register(FIFO_V29_MAXIMUM_BASE + offset)?;
                telemetry.event_transitions[channel] =
                    registers.read_register(FIFO_V29_EVENTS_BASE + offset)?;
            }
            telemetry.snapshot_valid = true;
            telemetry.snapshot_generation = generation;
            return Ok(());
        }
        if poll + 1 < FIFO_V29_SNAPSHOT_POLL_LIMIT {
            thread::sleep(FIFO_V29_SNAPSHOT_POLL_INTERVAL);
        }
    }
    telemetry.snapshot_valid = false;
    telemetry.snapshot_timeout_count += 1;
    Ok(())
}

fn probe_adc_v30_telemetry(
    registers: &XdmaRegisterDevice,
    firmware_minor: u16,
) -> Result<FpgaAdcV30Telemetry, XdmaError> {
    let mut telemetry = FpgaAdcV30Telemetry::default();
    if firmware_minor < 30 {
        return Ok(telemetry);
    }
    telemetry.build_id = registers.read_register(ADC_V30_BUILD_ID_REGISTER)?;
    telemetry.status = if telemetry.build_id == ADC_V30_EXPECTED_BUILD_ID {
        ExtendedTelemetryStatus::Available
    } else {
        ExtendedTelemetryStatus::MarkerMismatch
    };
    Ok(telemetry)
}

fn sample_adc_v30_telemetry(
    registers: &XdmaRegisterDevice,
    telemetry: &mut FpgaAdcV30Telemetry,
) -> Result<(), XdmaError> {
    if !telemetry.available() {
        return Ok(());
    }
    for _ in 0..ADC_V30_SNAPSHOT_RETRY_LIMIT {
        let before = registers.read_register(ADC_V30_SNAPSHOT_STATUS_REGISTER)?;
        if before & EXTENDED_SNAPSHOT_VALID == 0 {
            telemetry.snapshot_valid = false;
            return Ok(());
        }
        let mut candidate = telemetry.clone();
        for channel in 0..EXTENDED_ADC_CHANNELS {
            let offset = (channel * 4) as u64;
            candidate.channels[channel].episode_count =
                registers.read_register(ADC_V30_EPISODE_COUNT_BASE + offset)?;
            candidate.channels[channel].total_high_clocks =
                registers.read_register(ADC_V30_TOTAL_HIGH_CLOCKS_BASE + offset)?;
            candidate.channels[channel].longest_episode_clocks =
                registers.read_register(ADC_V30_LONGEST_EPISODE_BASE + offset)?;
            candidate.channels[channel].latest_episode_clocks =
                registers.read_register(ADC_V30_LATEST_EPISODE_BASE + offset)?;
            candidate.channels[channel].latest_episode_peak =
                registers.read_register(ADC_V30_LATEST_PEAK_BASE + offset)?;
        }
        let state = registers.read_register(ADC_V30_EPISODE_STATE_REGISTER)?;
        candidate.clock_hz = registers.read_register(ADC_V30_CLOCK_HZ_REGISTER)?;
        let after = registers.read_register(ADC_V30_SNAPSHOT_STATUS_REGISTER)?;
        if after == before {
            candidate.snapshot_valid = true;
            candidate.snapshot_generation = after as u16;
            for channel in 0..EXTENDED_ADC_CHANNELS {
                candidate.channels[channel].episode_active = state & (1 << channel) != 0;
                candidate.channels[channel].episode_valid = state & (1 << (8 + channel)) != 0;
            }
            *telemetry = candidate;
            return Ok(());
        }
    }
    telemetry.snapshot_valid = false;
    telemetry.snapshot_retry_failure_count += 1;
    Ok(())
}

/// Owned, receive-only XDMA DDC session used by the operational backend.
///
/// The register device remains armed for emergency receive-safe cleanup for
/// the session's entire lifetime. This type exposes no H2C device and cannot
/// key RF.
pub(crate) struct OperationalRxSession {
    prepared_at: Instant,
    stream_enabled_at: Option<Instant>,
    first_dequeue_at: Option<Instant>,
    prepared_reader: Option<(XdmaRegisterDevice, File)>,
    registers: Arc<Mutex<XdmaRegisterDevice>>,
    parser: DdcStreamParser,
    pool: Arc<OperationalRxBufferPool>,
    reader_stats: Arc<Mutex<RxCaptureStats>>,
    reader_stop: Arc<AtomicBool>,
    reader_wake: Arc<Wake>,
    rx_poll_interval: Duration,
    reader: Option<JoinHandle<()>>,
    reader_result: Option<Receiver<Result<(), XdmaError>>>,
    identity: SaturnIdentity,
    fifo_v29_telemetry: FpgaFifoV29Telemetry,
    adc_v30_telemetry: FpgaAdcV30Telemetry,
    per_ddc_almost_full_telemetry: PerDdcAlmostFullTelemetry,
    rx_counter_v31: rx_counter_v31::Owner,
    fifo_monitor_threshold_words: u32,
    fifo_policy: FifoStatusPolicy,
    last_dma_sequence: Option<u64>,
    pending_source: Option<(u64, Instant)>,
    frequency_hz: u32,
    rx_antenna: u8,
    rx_attenuation_db: u8,
    stopped: bool,
    #[cfg(feature = "managed-puresignal")]
    reader_gate: Arc<managed_feedback::ReaderGate>,
    #[cfg(feature = "managed-puresignal")]
    managed_feedback: Option<managed_feedback::ManagedFeedback>,
}

pub(crate) struct OperationalRxRead {
    pub(crate) samples_ready: bool,
    pub(crate) sample_pairs: u64,
    pub(crate) requires_drain: bool,
    pub(crate) source: Option<OperationalRxSource>,
}

#[derive(Clone, Copy)]
pub(crate) struct OperationalRxSource {
    pub(crate) first_sequence: u64,
    pub(crate) sequence: u64,
    pub(crate) read_started: Instant,
    pub(crate) completed_at: Instant,
    pub(crate) discontinuity: bool,
}

impl OperationalRxSession {
    pub(crate) fn open(
        frequency_hz: u32,
        rx_antenna: u8,
        rx_attenuation_db: u8,
    ) -> Result<Self, XdmaError> {
        let mut session = Self::prepare(frequency_hz, rx_antenna, rx_attenuation_db)?;
        session.start()?;
        Ok(session)
    }

    /// Open and prepare the sole session without enabling DDC streaming.
    pub(crate) fn prepare(
        frequency_hz: u32,
        rx_antenna: u8,
        rx_attenuation_db: u8,
    ) -> Result<Self, XdmaError> {
        let prepared_at = Instant::now();
        ensure_p2app_inactive()?;
        validate_frequency(frequency_hz)?;
        let rx_poll_interval = parse_rx_fifo_wait(env::var_os(RX_FIFO_WAIT_ENV).as_deref())?;
        let min_read_bytes =
            parse_dma_min_read_bytes(env::var_os(DMA_MIN_READ_BYTES_ENV).as_deref())?;
        let register_path = env::var_os("SATURN_BRIDGE_XDMA_USER_DEVICE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/dev/xdma0_user"));
        let ddc_path = env::var_os("SATURN_BRIDGE_XDMA_RX_DEVICE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DDC_DEVICE));
        let registers = Arc::new(Mutex::new(XdmaRegisterDevice::open(&register_path)?));
        // A second BAR register descriptor within this same radio owner is
        // not a second C2H owner. Snapshot request/polling stays on the control
        // handle; only the reader consumes read-to-clear 0x9000 during RX.
        let reader_registers = XdmaRegisterDevice::open_peripheral(&register_path)?;
        let identity = registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .identity()
            .clone();
        let (fifo_v29_telemetry, adc_v30_telemetry) = {
            let device = registers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                probe_fifo_v29_telemetry(&device, identity.firmware_minor)?,
                probe_adc_v30_telemetry(&device, identity.firmware_minor)?,
            )
        };
        let fifo_policy = FifoStatusPolicy::for_identity(&identity);
        let rx_counter_v31 = rx_counter_v31::Owner::for_build_id(identity.user_version);
        let dma = OpenOptions::new()
            .read(true)
            .open(&ddc_path)
            .map_err(|source| XdmaError::Io {
                action: "could not open operational XDMA DDC receive device",
                source,
            })?;
        let pool = Arc::new(OperationalRxBufferPool::new(
            OPERATIONAL_RX_BUFFER_COUNT,
            true,
        )?);
        let reader_stats = Arc::new(Mutex::new(RxCaptureStats {
            dma_min_read_bytes: min_read_bytes,
            ..RxCaptureStats::default()
        }));
        let reader_stop = Arc::new(AtomicBool::new(false));
        let reader_wake = Arc::new(Wake::default());
        Ok(Self {
            prepared_at,
            stream_enabled_at: None,
            first_dequeue_at: None,
            prepared_reader: Some((reader_registers, dma)),
            registers,
            parser: DdcStreamParser::new(direct_ddc_rate_word()),
            pool,
            reader_stats,
            reader_stop,
            reader_wake: reader_wake.clone(),
            rx_poll_interval,
            reader: None,
            reader_result: None,
            identity,
            fifo_v29_telemetry,
            adc_v30_telemetry,
            per_ddc_almost_full_telemetry: PerDdcAlmostFullTelemetry::default(),
            rx_counter_v31,
            fifo_monitor_threshold_words: 0,
            fifo_policy,
            last_dma_sequence: None,
            pending_source: None,
            frequency_hz,
            rx_antenna: rx_antenna.clamp(1, 3),
            rx_attenuation_db: rx_attenuation_db.min(31),
            stopped: true,
            #[cfg(feature = "managed-puresignal")]
            reader_gate: Arc::new(managed_feedback::ReaderGate::with_wake(reader_wake)),
            #[cfg(feature = "managed-puresignal")]
            managed_feedback: None,
        })
    }

    /// Keep the existing register, FIFO-reset and sole-reader sequence.
    pub(crate) fn start(&mut self) -> Result<(), XdmaError> {
        let (registers, dma) = self.prepared_reader.take().ok_or_else(|| {
            XdmaError::Incompatible("Direct RX session already started or closed".into())
        })?;
        self.stopped = false;
        if let Err(error) = self.configure(self.frequency_hz) {
            let _ = self.stop();
            return Err(error);
        }
        let min_read_bytes = self
            .reader_stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dma_min_read_bytes;
        match spawn_operational_reader(
            registers,
            dma,
            self.fifo_policy,
            min_read_bytes,
            self.pool.clone(),
            self.reader_stats.clone(),
            self.reader_stop.clone(),
            self.reader_wake.clone(),
            self.rx_poll_interval,
            #[cfg(feature = "managed-puresignal")]
            self.reader_gate.clone(),
        ) {
            Ok((reader, result)) => {
                self.reader = Some(reader);
                self.reader_result = Some(result);
                Ok(())
            }
            Err(error) => {
                let _ = self.stop();
                Err(error)
            }
        }
    }

    pub(crate) fn identity(&self) -> &SaturnIdentity {
        &self.identity
    }

    pub(crate) fn frequency_hz(&self) -> u32 {
        self.frequency_hz
    }

    pub(crate) fn stats(&self) -> RxCaptureStats {
        let mut combined = self
            .reader_stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        combined.frames = self.parser.stats.frames;
        combined.samples = self.parser.stats.samples;
        combined.header_resyncs = self.parser.stats.header_resyncs;
        combined.header_errors = self.parser.stats.header_errors;
        combined.host_discontinuities = self.parser.stats.host_discontinuities;
        combined.host_queue_age = self.parser.stats.host_queue_age.clone();
        combined.parser_latency = self.parser.stats.parser_latency.clone();
        combined.power_sum = self.parser.stats.power_sum;
        combined.power_samples = self.parser.stats.power_samples;
        combined.peak = self.parser.stats.peak;
        combined
    }

    /// Format existing owner observations at the 1 Hz publisher, after the
    /// short fixed-size stats clone has released the reader mutex. No new
    /// register access, reset, sample copy or work on the reader thread.
    pub(crate) fn acquisition_study_json(&self) -> String {
        let stats = self.stats();
        let fifo = &self.fifo_v29_telemetry;
        #[cfg(feature = "managed-puresignal")]
        let feedback_active = self.reader_gate.feedback_active();
        #[cfg(not(feature = "managed-puresignal"))]
        let feedback_active = false;
        let effective_interval = reader_poll_interval(self.rx_poll_interval, feedback_active);
        let mut counters = Vec::new();
        macro_rules! counter { ($($name:ident),+ $(,)?) => { $(
            counters.push(format!("\"{}\":{}", stringify!($name), stats.$name));
        )+ }; }
        counter!(
            fifo_polls,
            dma_reads,
            dma_bytes,
            frames,
            samples,
            header_resyncs,
            header_errors,
            fifo_depth_hwm,
            fifo_almost_full,
            fifo_empty_observations,
            fifo_overflows,
            fifo_over_threshold,
            fifo_startup_empty_observations,
            fifo_startup_over_threshold,
            host_buffer_drops,
            host_buffer_drop_bytes,
            host_discontinuities,
            host_ring_depth_hwm,
            host_pool_starvations
        );
        let relative = |at: Option<Instant>| {
            at.map(|at| {
                at.saturating_duration_since(self.prepared_at)
                    .as_micros()
                    .to_string()
            })
            .unwrap_or_else(|| "null".into())
        };
        let first_drop = stats.first_host_drop.map_or_else(
            || "null".into(),
            |drop| {
                format!(
                    "{{\"at_us\":{},\"next_dma_sequence\":{},\"bytes\":{}}}",
                    relative(Some(drop.at)),
                    drop.next_read_sequence,
                    drop.bytes
                )
            },
        );
        format!(concat!("{{\"schema\":\"xdma-acquisition-study-v1\",",
            "\"scope\":\"cumulative RX session; layout changes may be included\",",
            "\"fifo_poll_us\":{},\"dma_min_read_bytes\":{},\"dma_max_read_bytes\":{},",
            "\"reader_wait_mode\":\"notified-timer\",\"rx_fifo_poll_cap_us\":{},\"feedback_fifo_poll_us\":{},\"paused_wait_cap_us\":{},",
            "\"fifo_flag_coverage\":\"host latch observations; V30/V31 overflow input tied low; not FPGA loss coverage\",",
            "\"fifo_monitor_threshold_words\":{},\"counters\":{{{}}},",
            "\"startup_timing\":{{\"origin\":\"direct-session-prepare\",\"stream_enabled_us\":{},",
            "\"first_dma_completion_us\":{},\"first_dequeue_us\":{},\"first_host_drop\":{}}},",
            "\"latencies\":{{\"dma_read\":{},\"dma_completion_gap\":{},\"host_queue_age\":{},\"parser\":{}}},",
            "\"fifo_snapshot\":{{\"status\":\"{}\",\"valid\":{},\"generation\":{},",
            "\"scope\":\"last owner snapshot; acquisition age unknown; min/max/events are FPGA boot lifetime\",",
            "\"occupancy_words\":{:?},\"minimum_words\":{:?},\"maximum_words\":{:?},\"event_transitions\":{:?}}}}}"),
            effective_interval.as_micros(), stats.dma_min_read_bytes, DMA_MAX_READ_BYTES,
            self.rx_poll_interval.as_micros(), FIFO_POLL_INTERVAL.as_micros(), PAUSED_READER_WAIT.as_micros(),
            self.fifo_monitor_threshold_words, counters.join(","),
            relative(self.stream_enabled_at), relative(stats.first_dma_completion),
            relative(self.first_dequeue_at), first_drop,
            stats.dma_read_latency.cumulative_json(), stats.dma_completion_gap.cumulative_json(),
            stats.host_queue_age.cumulative_json(), stats.parser_latency.cumulative_json(),
            fifo.status.label(), fifo.snapshot_valid, fifo.snapshot_generation,
            fifo.occupancy_words, fifo.minimum_words, fifo.maximum_words, fifo.event_transitions)
    }

    pub(crate) fn verify_receive_safe(&self) -> Result<(), XdmaError> {
        self.registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .verify_safe_receive_state()
    }

    pub(crate) fn tune(&mut self, frequency_hz: u32) -> Result<(), XdmaError> {
        validate_frequency(frequency_hz)?;
        let rx_filter = alex_rx_filter_word(frequency_hz);
        #[cfg(feature = "managed-puresignal")]
        let rx_filter = self
            .managed_feedback
            .as_mut()
            .map_or(rx_filter, |m| m.observer_receive_filter(rx_filter));
        let registers = self
            .registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registers.write_register(
            ALEX_TX_FILTER_RX_ANTENNA_REGISTER,
            alex_receive_state_word(frequency_hz, self.rx_antenna),
        )?;
        registers.write_register(ALEX_RX_FILTER_REGISTER, rx_filter)?;
        registers.write_register(
            DDC6_FREQUENCY_REGISTER,
            frequency_to_phase_word(frequency_hz),
        )?;
        self.frequency_hz = frequency_hz;
        Ok(())
    }

    pub(crate) fn set_rx_antenna(&mut self, antenna: u8) -> Result<(), XdmaError> {
        let antenna = antenna.clamp(1, 3);
        self.registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .write_register(
                ALEX_TX_FILTER_RX_ANTENNA_REGISTER,
                alex_receive_state_word(self.frequency_hz, antenna),
            )?;
        self.rx_antenna = antenna;
        Ok(())
    }

    pub(crate) fn set_rx_attenuation(&mut self, attenuation_db: u8) -> Result<(), XdmaError> {
        let attenuation_db = attenuation_db.min(31);
        #[cfg(feature = "managed-puresignal")]
        if let Some(managed) = &mut self.managed_feedback {
            managed.observer_receive_attenuation(attenuation_db);
        }
        self.registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .update_register(
                ADC_ATTENUATION_REGISTER,
                |value| adc1_rx_attenuation_word(value, attenuation_db),
                "could not set ADC1 receive attenuation",
            )?;
        self.rx_attenuation_db = attenuation_db;
        Ok(())
    }

    pub(crate) fn read_adc_telemetry(&self) -> Result<(u8, u16, u16), XdmaError> {
        let registers = self
            .registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let overflow = (registers.read_register(ADC_OVERFLOW_REGISTER)? & 0x03) as u8;
        let adc1_peak = registers
            .read_register(ADC1_PEAK_REGISTER)?
            .min(u32::from(u16::MAX)) as u16;
        let adc2_peak = registers
            .read_register(ADC2_PEAK_REGISTER)?
            .min(u32::from(u16::MAX)) as u16;
        Ok((overflow, adc1_peak, adc2_peak))
    }

    /// Same active-high PTT_IN1 bit used by Saturn's GetPTTInput(). Reading
    /// status uses the existing acquisition owner; no additional DMA reader.
    pub(crate) fn read_ptt_input(&self) -> Result<bool, XdmaError> {
        let registers = self.registers.lock().unwrap_or_else(|e| e.into_inner());
        Ok(registers.read_register(0x4000)? & 1 != 0)
    }

    pub(crate) fn sample_extended_telemetry(&mut self) -> Result<(), XdmaError> {
        let registers = self
            .registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sample_fifo_v29_telemetry(&registers, &mut self.fifo_v29_telemetry)?;
        sample_adc_v30_telemetry(&registers, &mut self.adc_v30_telemetry)
    }

    pub(crate) fn sample_per_ddc_almost_full_telemetry(&mut self) -> Result<(), XdmaError> {
        let result = self
            .registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .read_register(DDC_ALMOST_FULL_REGISTER);
        self.per_ddc_almost_full_telemetry.observe_read(result)
    }

    pub(crate) fn per_ddc_almost_full_telemetry(&self) -> &PerDdcAlmostFullTelemetry {
        &self.per_ddc_almost_full_telemetry
    }

    pub(crate) fn sample_rx_counter_v31(&mut self) {
        if !self.rx_counter_v31.is_enabled() {
            return;
        }
        let registers = self
            .registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.rx_counter_v31.maybe_sample(&*registers);
    }

    pub(crate) fn rx_counter_v31_json(&self) -> String {
        self.rx_counter_v31.json()
    }

    pub(crate) fn fifo_monitor_threshold_words(&self) -> u32 {
        self.fifo_monitor_threshold_words
    }

    pub(crate) fn fifo_v29_telemetry(&self) -> &FpgaFifoV29Telemetry {
        &self.fifo_v29_telemetry
    }

    pub(crate) fn adc_v30_telemetry(&self) -> &FpgaAdcV30Telemetry {
        &self.adc_v30_telemetry
    }

    pub(crate) fn read_iq(
        &mut self,
        iq_samples: &mut Vec<f32>,
    ) -> Result<OperationalRxRead, XdmaError> {
        self.read_iq_inner(Some(iq_samples))
    }

    /// Drain and validate one queued DMA buffer without expanding 24-bit IQ
    /// into floating point samples. Framing, sequence, FIFO, and loss counters
    /// remain identical to the decoded path.
    pub(crate) fn read_iq_discard(&mut self) -> Result<OperationalRxRead, XdmaError> {
        self.read_iq_inner(None)
    }

    fn read_iq_inner(
        &mut self,
        mut iq_samples: Option<&mut Vec<f32>>,
    ) -> Result<OperationalRxRead, XdmaError> {
        #[cfg(feature = "managed-puresignal")]
        self.service_managed_feedback()?;
        if let Some(output) = iq_samples.as_deref_mut() {
            output.clear();
        }
        self.check_reader_result()?;
        let Some(filled) = self.pool.try_take_ready() else {
            return Ok(OperationalRxRead {
                samples_ready: false,
                sample_pairs: 0,
                requires_drain: false,
                source: None,
            });
        };
        self.first_dequeue_at.get_or_insert_with(Instant::now);
        self.parser
            .stats
            .host_queue_age
            .record(filled.completed_at.elapsed());

        let discontinuity = self.last_dma_sequence.map_or(
            {
                #[cfg(feature = "managed-puresignal")]
                if self.managed_feedback.is_some() {
                    false
                } else {
                    filled.sequence != 0
                }
                #[cfg(not(feature = "managed-puresignal"))]
                {
                    filled.sequence != 0
                }
            },
            |previous| filled.sequence != previous.wrapping_add(1),
        );
        if discontinuity {
            self.parser.mark_host_discontinuity();
            self.pending_source = None;
        }
        self.last_dma_sequence = Some(filled.sequence);
        let mut source = OperationalRxSource {
            first_sequence: filled.sequence,
            sequence: filled.sequence,
            read_started: filled.observed_at,
            completed_at: filled.completed_at,
            discontinuity: discontinuity || filled.host_loss_before,
        };
        let samples_before = self.parser.stats.samples;
        let parse_started = Instant::now();
        #[cfg(feature = "managed-puresignal")]
        if let Some(managed) = &mut self.managed_feedback {
            if managed.stream.is_none() && managed.saved.is_some() {
                self.pool.recycle(filled.buffer);
                return Ok(OperationalRxRead {
                    samples_ready: false,
                    sample_pairs: 0,
                    requires_drain: self.pool.ready_len() != 0,
                    source: Some(source),
                });
            }
            let requested = managed
                .stream
                .as_ref()
                .map(|s| s.scope())
                .is_some_and(|s| managed.accepts(s));
            if let Some(stream) = &mut managed.stream {
                if !requested {
                    self.pool.recycle(filled.buffer);
                    return Ok(OperationalRxRead {
                        samples_ready: false,
                        sample_pairs: 0,
                        requires_drain: self.pool.ready_len() != 0,
                        source: Some(source),
                    });
                }
                let scope = stream.scope();
                managed.discarded_iq.clear();
                let output = iq_samples
                    .as_deref_mut()
                    .unwrap_or(&mut managed.discarded_iq);
                let result = if (discontinuity || filled.host_loss_before)
                    && filled.feedback_scope == Some(stream.scope())
                {
                    Err(saturn_bridge::puresignal::Fault::SequenceGap)
                } else {
                    stream.direct(
                        filled.feedback_scope,
                        filled.buffer.as_slice(filled.len),
                        filled.observed_at,
                        output,
                    )
                };
                let samples = output.len() as u64 / 2;
                self.parser.stats.samples += samples;
                self.parser.stats.frames += samples / 8;
                self.parser
                    .stats
                    .parser_latency
                    .record(parse_started.elapsed());
                self.pool.recycle(filled.buffer);
                if let Err(fault) = result {
                    managed.data_fault(scope, fault);
                    managed.stream = None; // retain restoration service after a data fault
                    return Ok(OperationalRxRead {
                        samples_ready: false,
                        sample_pairs: 0,
                        requires_drain: self.pool.ready_len() != 0,
                        source: Some(source),
                    });
                }
                return Ok(OperationalRxRead {
                    samples_ready: samples != 0,
                    sample_pairs: samples,
                    requires_drain: self.pool.ready_len() != 0,
                    source: Some(source),
                });
            }
        }
        let pending_source = if self.parser.pending.is_empty() {
            None
        } else {
            self.pending_source
        };
        if let Some((sequence, started)) = pending_source {
            source.first_sequence = sequence;
            source.read_started = started;
        }
        let resyncs_before = self.parser.stats.header_resyncs;
        let parse_result = if let Some(output) = iq_samples.as_deref_mut() {
            self.parser.feed(filled.buffer.as_slice(filled.len), output)
        } else {
            self.parser.feed_discard(filled.buffer.as_slice(filled.len))
        };
        self.parser
            .stats
            .parser_latency
            .record(parse_started.elapsed());
        self.pending_source = if self.parser.pending.is_empty() {
            None
        } else if self.parser.pending.len() > filled.len {
            pending_source
        } else {
            Some((filled.sequence, filled.observed_at))
        };
        source.discontinuity |= self.parser.stats.header_resyncs != resyncs_before;
        self.pool.recycle(filled.buffer);
        parse_result?;
        Ok(OperationalRxRead {
            samples_ready: self.parser.stats.samples != samples_before,
            sample_pairs: self.parser.stats.samples.saturating_sub(samples_before),
            requires_drain: self.pool.ready_len() != 0,
            source: Some(source),
        })
    }

    /// Parse any raw data queued during startup bookkeeping. The dedicated
    /// reader continues draining hardware throughout this work; this bounded
    /// pass only reduces downstream latency before clients are admitted.
    pub(crate) fn drain_startup_fifo(
        &mut self,
        iq_samples: &mut Vec<f32>,
    ) -> Result<(), XdmaError> {
        for _ in 0..STARTUP_HOST_DRAIN_MAX_READS {
            let outcome = self.read_iq(iq_samples)?;
            if !outcome.requires_drain {
                return Ok(());
            }
        }
        Ok(())
    }

    fn check_reader_result(&self) -> Result<(), XdmaError> {
        let Some(result) = &self.reader_result else {
            return Ok(());
        };
        match result.try_recv() {
            Ok(Ok(())) => Err(XdmaError::Incompatible(
                "direct XDMA RX reader stopped unexpectedly".into(),
            )),
            Ok(Err(error)) => Err(error),
            Err(TryRecvError::Empty) => Ok(()),
            Err(TryRecvError::Disconnected) => Err(XdmaError::Incompatible(
                "direct XDMA RX reader result channel disconnected unexpectedly".into(),
            )),
        }
    }

    fn configure(&mut self, frequency_hz: u32) -> Result<(), XdmaError> {
        self.disable_stream()?;
        thread::sleep(Duration::from_millis(1));
        self.reset_fifo()?;
        let fifo_reset_completed_at = Instant::now();
        let fifo_reset_completed_at_ms = epoch_millis();
        self.registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .enable_network_byte_order()?;
        {
            let device = self
                .registers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.fifo_monitor_threshold_words = configure_fifo_monitor_threshold(&device)?;
            device.read_register(DDC_FIFO_MONITOR_REGISTER)?;
        }
        self.registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .write_register(DDC_RATE_REGISTER, direct_ddc_rate_word())?;
        self.tune(frequency_hz)?;
        // piHPSDR writes the ADC step attenuator on every Protocol 2
        // high-priority update. Direct XDMA must likewise establish the
        // model's receive attenuation while claiming hardware ownership;
        // otherwise a value left by P2 can survive while the model reports
        // ATT Off and the S-meter compensation assumes zero attenuation.
        self.set_rx_attenuation(self.rx_attenuation_db)?;
        self.registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .update_register(
                DDC_INPUT_SELECT_REGISTER,
                |value| (value & !DDC6_ADC_MASK) | DDC_STREAM_ENABLE_BIT,
                "could not route ADC1 and enable operational direct DDC stream",
            )?;
        let enabled_at = Instant::now();
        self.stream_enabled_at = Some(enabled_at);
        thread::sleep(Duration::from_millis(1));
        // The disabled DDC mux does not drain its small per-DDC FIFOs, so a
        // pre-enable read would immediately re-latch all ten almost-full bits.
        // Preserve the post-enable/reset observation as ambiguous startup
        // evidence; it is not counted as a steady-state observation window.
        let startup_6000 = self
            .registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .read_register(DDC_ALMOST_FULL_REGISTER);
        let sampled_at_ms = epoch_millis();
        let after_fifo_reset_us = fifo_reset_completed_at
            .elapsed()
            .as_micros()
            .min(u64::MAX as u128) as u64;
        let after_enable_us = enabled_at.elapsed().as_micros().min(u64::MAX as u128) as u64;
        if let Err(error) = self.per_ddc_almost_full_telemetry.observe_startup_read(
            startup_6000,
            sampled_at_ms,
            fifo_reset_completed_at_ms,
            after_fifo_reset_us,
            after_enable_us,
        ) {
            eprintln!("saturn-bridge: per-DDC almost-full startup read failed: {error}");
        }
        let startup = FifoSnapshot::decode(
            self.registers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .read_register(DDC_FIFO_MONITOR_REGISTER)?,
        );
        self.reader_stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .observe_startup_fifo(startup, self.fifo_policy);
        Ok(())
    }

    fn disable_stream(&self) -> Result<(), XdmaError> {
        self.registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .update_register(
                DDC_INPUT_SELECT_REGISTER,
                |value| value & !DDC_STREAM_ENABLE_BIT,
                "could not disable operational direct DDC stream",
            )
    }

    fn reset_fifo(&self) -> Result<(), XdmaError> {
        let registers = self
            .registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registers.update_register(
            FIFO_RESET_REGISTER,
            |value| value & !DDC_FIFO_RESET_BIT,
            "could not assert operational direct DDC FIFO reset",
        )?;
        registers.update_register(
            FIFO_RESET_REGISTER,
            |value| value | DDC_FIFO_RESET_BIT,
            "could not release operational direct DDC FIFO reset",
        )
    }

    pub(crate) fn stop(&mut self) -> Result<(), XdmaError> {
        if self.stopped {
            return Ok(());
        }
        self.reader_stop.store(true, Ordering::SeqCst);
        self.reader_wake.notify();
        let reader_join = self.reader.take().map_or(Ok(()), |reader| {
            reader.join().map_err(|_| {
                XdmaError::Incompatible("direct XDMA RX reader thread panicked".into())
            })
        });
        let disable = self.disable_stream();
        thread::sleep(Duration::from_millis(1));
        let clear_rates = self
            .registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .write_register(DDC_RATE_REGISTER, 0);
        let reset = self.reset_fifo();
        let safe = self
            .registers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .force_safe_receive_state();
        let result = reader_join
            .and(disable)
            .and(clear_rates)
            .and(reset)
            .and(safe);
        self.stopped = result.is_ok();
        result
    }
}

fn adc1_rx_attenuation_word(value: u32, attenuation_db: u8) -> u32 {
    (value & !ADC1_RX_ATTENUATION_MASK) | u32::from(attenuation_db.min(31))
}

impl Drop for OperationalRxSession {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("saturn-bridge: operational XDMA RX cleanup failed: {error}");
        }
    }
}

pub fn run_phase2_rx_probe() -> Result<(), XdmaError> {
    ensure_p2app_inactive()?;
    let config = RxProbeConfig::from_env()?;
    let register_path = env::var_os("SATURN_BRIDGE_XDMA_USER_DEVICE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/dev/xdma0_user"));
    let ddc_path = env::var_os("SATURN_BRIDGE_XDMA_RX_DEVICE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DDC_DEVICE));

    let mut registers = XdmaRegisterDevice::open(&register_path)?;
    let identity: SaturnIdentity = registers.identity().clone();
    let fifo_policy = FifoStatusPolicy::for_identity(&identity);
    let started = Instant::now();
    let mut session =
        RxDdcSession::start(&mut registers, &ddc_path, config.frequency_hz, fifo_policy)?;
    let capture = session.capture(config.duration);
    let stop = session.stop();
    drop(session);
    let stats = capture?;
    stop?;
    registers.close_safely()?;
    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    let sample_rate = stats.samples as f64 / elapsed;

    record_probe_outcome(
        2,
        "rx-ddc",
        "passed",
        "receive-safe-verified",
        None,
        &[
            (
                "device",
                TelemetryValue::text(ddc_path.display().to_string()),
            ),
            ("product", TelemetryValue::number(identity.product_id)),
            ("pcb", TelemetryValue::number(identity.pcb_version)),
            (
                "firmware",
                TelemetryValue::text(format!(
                    "{}.{}",
                    identity.firmware_major, identity.firmware_minor
                )),
            ),
            ("ddc", TelemetryValue::number(DIRECT_DDC_INDEX)),
            ("adc", TelemetryValue::text("ADC1")),
            ("frequency_hz", TelemetryValue::number(config.frequency_hz)),
            (
                "sample_rate_khz",
                TelemetryValue::number(DIRECT_DDC_SAMPLE_RATE_KHZ),
            ),
            (
                "duration_ms",
                TelemetryValue::number(config.duration.as_millis()),
            ),
            ("frames", TelemetryValue::number(stats.frames)),
            ("samples", TelemetryValue::number(stats.samples)),
            ("observed_sample_rate", TelemetryValue::number(sample_rate)),
            ("dma_reads", TelemetryValue::number(stats.dma_reads)),
            ("dma_bytes", TelemetryValue::number(stats.dma_bytes)),
            ("fifo_hwm", TelemetryValue::number(stats.fifo_depth_hwm)),
            (
                "fifo_almost_full",
                TelemetryValue::number(stats.fifo_almost_full),
            ),
            (
                "fifo_empty_observations",
                TelemetryValue::number(stats.fifo_empty_observations),
            ),
            (
                "fifo_overflow",
                TelemetryValue::number(stats.fifo_overflows),
            ),
            (
                "fifo_threshold",
                TelemetryValue::number(stats.fifo_over_threshold),
            ),
            (
                "fifo_underflow",
                TelemetryValue::number(stats.fifo_underflows),
            ),
            (
                "header_resync",
                TelemetryValue::number(stats.header_resyncs),
            ),
            ("header_errors", TelemetryValue::number(stats.header_errors)),
            ("rms_dbfs", TelemetryValue::number(stats.rms_dbfs())),
            ("peak", TelemetryValue::number(stats.peak)),
            ("rf_keyed", TelemetryValue::boolean(false)),
        ],
    );

    println!(
        "saturn-bridge: XDMA Phase 2 RX probe passed device={} product={} pcb={} firmware={}.{} ddc={} adc=ADC1 frequency={}Hz rate={}kHz duration_ms={} frames={} frame_seq=0..{} samples={} sample_rate={:.1}/s dma_reads={} dma_bytes={} fifo_hwm={} fifo_almost_full={} fifo_empty_observations={} fifo_overflow={} fifo_threshold={} fifo_startup_underflow={} fifo_underflow={} header_resync={} header_errors={} rms={:.1}dBFS peak={:.4}",
        ddc_path.display(),
        identity.product_id,
        identity.pcb_version,
        identity.firmware_major,
        identity.firmware_minor,
        DIRECT_DDC_INDEX,
        config.frequency_hz,
        DIRECT_DDC_SAMPLE_RATE_KHZ,
        config.duration.as_millis(),
        stats.frames,
        stats.frames.saturating_sub(1),
        stats.samples,
        sample_rate,
        stats.dma_reads,
        stats.dma_bytes,
        stats.fifo_depth_hwm,
        stats.fifo_almost_full,
        stats.fifo_empty_observations,
        stats.fifo_overflows,
        stats.fifo_over_threshold,
        u8::from(stats.fifo_startup_underflow),
        stats.fifo_underflows,
        stats.header_resyncs,
        stats.header_errors,
        stats.rms_dbfs(),
        stats.peak,
    );
    println!(
        "saturn-bridge: XDMA Phase 2 RX cleanup completed; DDC stream disabled, rate word cleared, FIFO reset, and RF remains receive-safe"
    );
    Ok(())
}

fn direct_ddc_rate_word() -> u32 {
    DIRECT_DDC_RATE_CODE << (DIRECT_DDC_INDEX * 3)
}

fn direct_ddc_sample_words() -> usize {
    RATE_CODES_TO_SAMPLE_WORDS[DIRECT_DDC_RATE_CODE as usize]
}

pub(crate) fn validate_frequency(frequency_hz: u32) -> Result<(), XdmaError> {
    if frequency_hz > (ADC_SAMPLE_CLOCK_HZ as u32 / 2) {
        return Err(XdmaError::Incompatible(format!(
            "direct XDMA RX frequency {frequency_hz} Hz exceeds the 61.44 MHz Nyquist limit"
        )));
    }
    Ok(())
}

fn frequency_to_phase_word(frequency_hz: u32) -> u32 {
    let numerator = u128::from(frequency_hz) * (1u128 << 32);
    ((numerator + (ADC_SAMPLE_CLOCK_HZ / 2)) / ADC_SAMPLE_CLOCK_HZ) as u32
}

fn dma_read_size(depth_words: usize) -> usize {
    dma_read_size_for_min(depth_words, DMA_MIN_READ_BYTES)
}

fn parse_dma_min_read_bytes(value: Option<&std::ffi::OsStr>) -> Result<usize, XdmaError> {
    match value {
        None => Ok(DMA_MIN_READ_BYTES),
        Some(value) => match value.to_str() {
            Some("4096") => Ok(4096),
            Some("8192") => Ok(8192),
            Some("16384") => Ok(16384),
            _ => Err(XdmaError::Incompatible(format!(
                "{DMA_MIN_READ_BYTES_ENV} must be 4096, 8192, or 16384 bytes"
            ))),
        },
    }
}

fn dma_read_size_for_min(depth_words: usize, min_read_bytes: usize) -> usize {
    let available_bytes = depth_words.saturating_mul(FIFO_WORD_BYTES);
    if available_bytes < min_read_bytes {
        0
    } else if available_bytes >= DMA_MAX_READ_BYTES {
        DMA_MAX_READ_BYTES
    } else if available_bytes >= 16384 {
        16384
    } else if available_bytes >= 8192 {
        8192
    } else {
        DMA_MIN_READ_BYTES
    }
}

fn analyse_rate_word(mut rate_word: u32) -> Result<[usize; 10], XdmaError> {
    let mut counts = [0usize; 10];
    let mut ddc = 0usize;
    while ddc < counts.len() {
        let rate = (rate_word & 0x7) as usize;
        if rate == 7 {
            if ddc + 1 >= counts.len() {
                return Err(XdmaError::Incompatible(
                    "DDC9 cannot be an interleave marker".into(),
                ));
            }
            rate_word >>= 3;
            let paired_rate = (rate_word & 0x7) as usize;
            counts[ddc] = RATE_CODES_TO_SAMPLE_WORDS[paired_rate] * 2;
            counts[ddc + 1] = 0;
            ddc += 2;
        } else {
            counts[ddc] = RATE_CODES_TO_SAMPLE_WORDS[rate];
            ddc += 1;
        }
        rate_word >>= 3;
    }
    Ok(counts)
}

fn find_rate_header(bytes: &[u8], expected_rate_word: u32) -> Option<usize> {
    (0..bytes.len().saturating_sub(7))
        .step_by(FIFO_WORD_BYTES)
        .find(|offset| {
            bytes[*offset + 7] == 0x80
                && u32::from_le_bytes(bytes[*offset..*offset + 4].try_into().unwrap())
                    == expected_rate_word
        })
}

fn signed_24_be(bytes: &[u8]) -> i32 {
    let mut value = ((bytes[0] as i32) << 16) | ((bytes[1] as i32) << 8) | bytes[2] as i32;
    if value & 0x0080_0000 != 0 {
        value |= !0x00ff_ffff;
    }
    value
}

fn parse_env_u32(name: &str, default: u32) -> Result<u32, XdmaError> {
    match env::var(name) {
        Ok(value) => value.parse::<u32>().map_err(|_| {
            XdmaError::Incompatible(format!("{name} must be an unsigned 32-bit integer"))
        }),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(XdmaError::Incompatible(format!(
            "could not read {name}: {error}"
        ))),
    }
}

fn parse_env_u64(name: &str, default: u64) -> Result<u64, XdmaError> {
    match env::var(name) {
        Ok(value) => value
            .parse::<u64>()
            .map_err(|_| XdmaError::Incompatible(format!("{name} must be an unsigned integer"))),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(XdmaError::Incompatible(format!(
            "could not read {name}: {error}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "managed-puresignal")]
    #[test]
    fn study_reports_actual_owner_stats_without_register_access_or_rf_claims() {
        use std::io::Write;
        let files = crate::xdma_tx_radio::offline_fixture::DirectFixture::new();
        let mut rx = managed_feedback::tests::session(&files.register_path());
        {
            let mut stats = rx.reader_stats.lock().unwrap();
            stats.dma_reads = 7;
            stats.dma_bytes = 28672;
            stats.dma_min_read_bytes = 4096;
            stats.host_buffer_drops = 2;
            stats.dma_completion_gap.record(Duration::from_micros(1500));
            stats.dma_completion_gap.record(Duration::from_micros(4500));
        }
        rx.parser.stats.samples = 91;
        rx.fifo_v29_telemetry.snapshot_valid = true;
        rx.fifo_v29_telemetry.occupancy_words = [123, 0, 0, 0];
        let before = std::fs::read(files.register_path()).unwrap();
        let json = rx.acquisition_study_json();
        assert_eq!(before, std::fs::read(files.register_path()).unwrap());
        let mut child = std::process::Command::new("python3")
            .args([
                "-c",
                r#"
import json,sys
x=json.load(sys.stdin)
assert x['schema']=='xdma-acquisition-study-v1'
assert x['fifo_poll_us']==500 and x['dma_min_read_bytes']==4096
assert x['feedback_fifo_poll_us']==250 and x['reader_wait_mode']=='notified-timer'
assert x['counters']['dma_reads']==7 and x['counters']['samples']==91
assert x['counters']['host_buffer_drops']==2
h=x['latencies']['dma_completion_gap']
assert h['count']==sum(h['buckets'])==2 and h['max_us']==4500
assert h['buckets'][11]==h['buckets'][13]==1
assert x['fifo_snapshot']['occupancy_words']==[123,0,0,0]
assert 'rf_safe' not in x
"#,
            ])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(json.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn rx_wait_cap_is_bounded_and_feedback_retains_250_us() {
        assert_eq!(
            parse_rx_fifo_wait(None).unwrap(),
            Duration::from_micros(500)
        );
        for us in [250, 500] {
            let input = us.to_string();
            let cap = parse_rx_fifo_wait(Some(std::ffi::OsStr::new(&input))).unwrap();
            assert_eq!(reader_poll_interval(cap, false), Duration::from_micros(us));
            assert_eq!(reader_poll_interval(cap, true), FIFO_POLL_INTERVAL);
        }
        for input in ["0", "501", "1000", "", "-1", "500 "] {
            assert!(parse_rx_fifo_wait(Some(std::ffi::OsStr::new(input))).is_err());
        }
    }

    #[cfg(feature = "managed-puresignal")]
    #[test]
    fn real_reader_fifo_wait_is_woken_for_pause_and_session_stop() {
        use crate::xdma_tx_radio::offline_fixture::DirectFixture;
        let files = DirectFixture::new();
        let mut rx = managed_feedback::tests::session(&files.register_path());
        rx.stopped = false;
        let regs = XdmaRegisterDevice::open_peripheral(&files.register_path()).unwrap();
        let dma = File::open(files.register_path()).unwrap();
        let stop = rx.reader_stop.clone();
        let wake = rx.reader_wake.clone();
        let pool = rx.pool.clone();
        let stats = rx.reader_stats.clone();
        let gate = rx.reader_gate.clone();
        // A deliberately long test wait proves notification, not timer expiry.
        // Production parsing accepts only 250/500 us. No device or RT thread.
        rx.reader = Some(thread::spawn(move || {
            run_operational_reader(
                regs,
                dma,
                FifoStatusPolicy::Legacy,
                4096,
                pool,
                stats,
                stop,
                wake,
                Duration::from_secs(30),
                gate,
            )
            .unwrap();
        }));
        let started = Instant::now();
        while rx.reader_stats.lock().unwrap().fifo_polls == 0 {
            assert!(started.elapsed() < Duration::from_secs(1));
            thread::yield_now();
        }
        let (cancel_guard, watchdog) = mpsc::channel();
        let guard_wake = rx.reader_wake.clone();
        let guard_stop = rx.reader_stop.clone();
        let guard = thread::spawn(move || {
            if watchdog.recv_timeout(Duration::from_secs(1)).is_err() {
                guard_stop.store(true, Ordering::SeqCst);
                guard_wake.notify();
            }
        });
        let pause_started = Instant::now();
        assert!(managed_feedback::tests::request_pause_and_wait(&rx, 79));
        assert!(pause_started.elapsed() < Duration::from_millis(500));
        managed_feedback::tests::resume_reader(&rx);
        let stop_started = Instant::now();
        rx.stop().unwrap();
        cancel_guard.send(()).unwrap();
        guard.join().unwrap();
        assert!(stop_started.elapsed() < Duration::from_millis(500));
        assert!(rx.reader.is_none());
    }

    fn write_i24_be(dest: &mut [u8], value: i32) {
        let value = value.clamp(-(1 << 23), (1 << 23) - 1);
        dest[0] = ((value >> 16) & 0xff) as u8;
        dest[1] = ((value >> 8) & 0xff) as u8;
        dest[2] = (value & 0xff) as u8;
    }

    fn test_frame() -> Vec<u8> {
        let mut frame = vec![0u8; (direct_ddc_sample_words() + 1) * FIFO_WORD_BYTES];
        frame[0..4].copy_from_slice(&direct_ddc_rate_word().to_le_bytes());
        frame[4..8].copy_from_slice(&0x8000_0000u32.to_le_bytes());
        for (index, word) in frame[8..].chunks_exact_mut(8).enumerate() {
            write_i24_be(&mut word[0..3], 1000 + index as i32);
            write_i24_be(&mut word[3..6], -2000 - index as i32);
        }
        frame
    }

    #[test]
    fn per_ddc_almost_full_tracks_read_windows_and_invalidates_failed_reads() {
        let mut telemetry = PerDdcAlmostFullTelemetry::default();
        assert_eq!(telemetry.status, PerDdcAlmostFullStatus::NotSampled);
        assert_eq!(telemetry.last_mask, None);

        // Preserve the ambiguous post-enable/reset interval separately from
        // steady-state observation windows.
        telemetry
            .observe_startup_read(Ok(1 << 6), 1_000, 900, 1_400, 1_200)
            .unwrap();
        assert_eq!(telemetry.startup_status, PerDdcAlmostFullStatus::Ok);
        assert_eq!(telemetry.startup_mask, Some(1 << 6));
        assert_eq!(telemetry.startup_sampled_at_ms, Some(1_000));
        assert_eq!(telemetry.startup_fifo_reset_completed_at_ms, Some(900));
        assert_eq!(telemetry.startup_after_fifo_reset_us, Some(1_400));
        assert_eq!(telemetry.startup_after_enable_us, Some(1_200));
        assert_eq!(telemetry.successful_reads, 0);
        assert_eq!(telemetry.observations[6], 0);

        telemetry.observe_read(Ok(0)).unwrap();
        assert_eq!(telemetry.status, PerDdcAlmostFullStatus::Ok);
        assert_eq!(telemetry.last_mask, Some(0));
        assert_eq!(telemetry.successful_reads, 1);
        assert_eq!(telemetry.observations, [0; DDC_ALMOST_FULL_CHANNELS]);

        telemetry
            .observe_read(Ok((1 << 0) | (1 << 6) | (1 << 9)))
            .unwrap();
        telemetry.observe_read(Ok(1 << 6)).unwrap();
        assert_eq!(telemetry.observations[0], 1);
        assert_eq!(telemetry.observations[6], 2);
        assert_eq!(telemetry.observations[9], 1);
        assert_eq!(telemetry.observations[5], 0);

        assert!(telemetry
            .observe_read(Err(XdmaError::Incompatible("test read failure".into())))
            .is_err());
        assert_eq!(telemetry.status, PerDdcAlmostFullStatus::ReadError);
        assert_eq!(telemetry.last_mask, None);
        assert_eq!(telemetry.read_failures, 1);
        assert_eq!(telemetry.successful_reads, 3);
        assert_eq!(telemetry.observations[6], 2);

        telemetry.observe_read(Ok(0)).unwrap();
        assert_eq!(telemetry.status, PerDdcAlmostFullStatus::Ok);
        assert_eq!(telemetry.last_mask, Some(0));
        assert_eq!(telemetry.read_failures, 1);
    }

    #[test]
    fn direct_rate_word_selects_only_ddc6_at_384khz() {
        let counts = analyse_rate_word(direct_ddc_rate_word()).unwrap();
        assert_eq!(counts[DIRECT_DDC_INDEX], 8);
        assert_eq!(counts.iter().sum::<usize>(), 8);
    }

    #[test]
    fn phase_word_uses_saturn_adc_clock() {
        assert_eq!(frequency_to_phase_word(0), 0);
        assert_eq!(frequency_to_phase_word(30_720_000), 0x4000_0000);
        assert_eq!(frequency_to_phase_word(61_440_000), 0x8000_0000);
    }

    #[test]
    fn receive_attenuation_clamps_and_preserves_other_adc_fields() {
        let original = 0xa5a5_ffe0;
        assert_eq!(adc1_rx_attenuation_word(original, 12), 0xa5a5_ffec);
        assert_eq!(adc1_rx_attenuation_word(original, 99), 0xa5a5_ffff);
    }

    #[test]
    fn parser_resynchronizes_and_accepts_split_frames() {
        let frame = test_frame();
        let mut stream = vec![0x55; 16];
        stream.extend_from_slice(&frame);
        stream.extend_from_slice(&frame);
        let mut parser = DdcStreamParser::new(direct_ddc_rate_word());
        let mut iq_samples = Vec::new();
        parser.feed(&stream[..32], &mut iq_samples).unwrap();
        parser.feed(&stream[32..], &mut iq_samples).unwrap();
        assert_eq!(parser.stats.frames, 2);
        assert_eq!(parser.stats.samples, 16);
        assert_eq!(iq_samples.len(), 32);
        assert!((iq_samples[0] - 1000.0 / 8_388_608.0).abs() < f32::EPSILON);
        assert!((iq_samples[1] - (-2000.0 / 8_388_608.0)).abs() < f32::EPSILON);
        assert_eq!(parser.stats.header_errors, 0);
        assert_eq!(parser.stats.header_resyncs, 1);
        assert!(parser.stats.peak > 0.0);
    }

    #[test]
    fn parser_rejects_a_framing_error_after_synchronization() {
        let frame = test_frame();
        let mut parser = DdcStreamParser::new(direct_ddc_rate_word());
        let mut iq_samples = Vec::new();
        parser.feed(&frame, &mut iq_samples).unwrap();

        let mut malformed = frame;
        malformed[7] = 0;
        let error = parser.feed(&malformed, &mut iq_samples).unwrap_err();
        assert!(error.to_string().contains("DDC stream framing error"));
        assert_eq!(parser.stats.header_errors, 1);
    }

    #[test]
    fn parser_preserves_exact_samples_and_partial_tails_at_all_chunk_sizes() {
        let mut stream = vec![0x55; 16];
        let mut expected = Vec::new();
        let mut seed = 0x1234_5678u32;
        let edge_values = [-8_388_608, -8_388_607, -1, 0, 1, 8_388_606, 8_388_607];
        for frame_index in 0..1024 {
            let mut frame = test_frame();
            for (index, word) in frame[8..].as_chunks_mut::<8>().0.iter_mut().enumerate() {
                for component in 0..2 {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let value = if frame_index == 0 {
                        edge_values[(index + component) % edge_values.len()]
                    } else {
                        (seed as i32) >> 8
                    };
                    write_i24_be(&mut word[component * 3..component * 3 + 3], value);
                    expected.push(value as f32 / 8_388_608.0);
                }
            }
            stream.extend_from_slice(&frame);
        }
        let expected_power = expected
            .as_chunks::<2>()
            .0
            .iter()
            .fold(0.0f64, |sum, pair| {
                sum + ((pair[0] * pair[0] + pair[1] * pair[1]) * 0.5) as f64
            });
        for size in [8, 16, 24, 64, 72, 80, 4096, 8192, 16384, 32768] {
            let mut parser = DdcStreamParser::new(direct_ddc_rate_word());
            let capacity = parser.pending.capacity();
            let mut actual = Vec::new();
            for chunk in stream.chunks(size) {
                parser.feed(chunk, &mut actual).unwrap();
                assert!(parser.pending.len() < 72);
            }
            assert_eq!(actual, expected, "chunk size {size}");
            assert_eq!(parser.stats.frames, 1024);
            assert_eq!(parser.stats.samples, 8192);
            assert_eq!(parser.stats.header_errors, 0);
            assert_eq!(parser.stats.power_samples, 8192);
            assert_eq!(parser.stats.power_sum, expected_power);
            assert_eq!(parser.stats.peak, 1.0);
            assert_eq!(parser.pending.capacity(), capacity);
            assert!(parser.pending.is_empty());
            let mut discard = DdcStreamParser::new(direct_ddc_rate_word());
            for chunk in stream.chunks(size) {
                discard.feed_discard(chunk).unwrap();
            }
            assert_eq!(discard.stats.frames, parser.stats.frames);
            assert_eq!(discard.stats.samples, parser.stats.samples);
            assert_eq!(discard.stats.header_resyncs, parser.stats.header_resyncs);
            assert_eq!(discard.stats.power_samples, 0);
            assert!(discard.pending.is_empty());
        }
    }

    #[test]
    fn parser_compacts_completed_frames_but_retains_fatal_header() {
        for discard in [false, true] {
            for corrupt_rate in [false, true] {
                let frame = test_frame();
                let mut malformed = frame.clone();
                malformed[if corrupt_rate { 0 } else { 7 }] ^= 1;
                let stream = [frame.clone(), frame, malformed.clone()].concat();
                let mut parser = DdcStreamParser::new(direct_ddc_rate_word());
                let mut iq = Vec::new();
                let result = if discard {
                    parser.feed_discard(&stream)
                } else {
                    parser.feed(&stream, &mut iq)
                };
                assert!(result.unwrap_err().to_string().contains("framing error"));
                assert_eq!(parser.stats.frames, 2);
                assert_eq!(parser.stats.samples, 16);
                assert_eq!(parser.stats.header_errors, 1);
                assert_eq!(parser.pending, malformed);
                assert_eq!(iq.len(), if discard { 0 } else { 32 });
            }
        }
    }

    #[test]
    fn parser_rejects_unaligned_input_without_consuming_partial_frame() {
        let frame = test_frame();
        let mut parser = DdcStreamParser::new(direct_ddc_rate_word());
        parser.feed_discard(&frame[..16]).unwrap();
        assert!(parser.feed_discard(&frame[16..17]).is_err());
        assert_eq!(parser.pending, frame[..16]);
        parser.feed_discard(&frame[16..]).unwrap();
        assert_eq!(parser.stats.frames, 1);
        assert!(parser.pending.is_empty());
    }

    #[test]
    fn parser_discard_path_preserves_framing_and_can_resume_decoding() {
        let frame = test_frame();
        let mut parser = DdcStreamParser::new(direct_ddc_rate_word());
        parser.feed_discard(&frame).unwrap();
        assert_eq!(parser.stats.frames, 1);
        assert_eq!(parser.stats.samples, 8);
        assert_eq!(parser.stats.power_samples, 0);

        let mut iq_samples = Vec::new();
        parser.feed(&frame, &mut iq_samples).unwrap();
        assert_eq!(parser.stats.frames, 2);
        assert_eq!(parser.stats.samples, 16);
        assert_eq!(parser.stats.power_samples, 8);
        assert_eq!(iq_samples.len(), 16);
        assert_eq!(parser.stats.header_errors, 0);
    }

    #[test]
    fn malformed_interleave_at_ddc9_is_rejected() {
        assert!(analyse_rate_word(7 << (9 * 3)).is_err());
    }

    #[test]
    fn dma_read_sizes_are_aligned_and_bounded() {
        assert_eq!(dma_read_size(511), 0);
        assert_eq!(dma_read_size(512), 4096);
        assert_eq!(dma_read_size(1024), 8192);
        assert_eq!(dma_read_size(2048), 16384);
        assert_eq!(dma_read_size(4096), 32768);
    }

    #[test]
    fn experimental_read_threshold_is_strict_and_never_exceeds_available_data() {
        use std::ffi::OsStr;
        assert_eq!(parse_dma_min_read_bytes(None).unwrap(), 4096);
        for min_bytes in [4096, 8192, 16384] {
            assert_eq!(
                parse_dma_min_read_bytes(Some(OsStr::new(&min_bytes.to_string()))).unwrap(),
                min_bytes
            );
            for depth in 0..=16385 {
                let size = dma_read_size_for_min(depth, min_bytes);
                assert_eq!(size % DMA_ALIGNMENT, 0);
                assert!(size <= depth * FIFO_WORD_BYTES);
                assert!(size <= DMA_MAX_READ_BYTES);
                assert!(size == 0 || size >= min_bytes);
                assert_eq!(size == 0, depth * FIFO_WORD_BYTES < min_bytes);
                if min_bytes == 4096 {
                    let legacy_size = match depth {
                        0..=511 => 0,
                        512..=1023 => 4096,
                        1024..=2047 => 8192,
                        2048..=4095 => 16384,
                        _ => 32768,
                    };
                    assert_eq!(size, legacy_size);
                }
            }
            assert_eq!(
                dma_read_size_for_min(usize::MAX, min_bytes),
                DMA_MAX_READ_BYTES
            );
        }
        for bad in ["", "0", "4095", "32768", "-4096", "4K", "8192 "] {
            assert!(parse_dma_min_read_bytes(Some(OsStr::new(bad))).is_err());
        }
    }

    #[test]
    fn legacy_fifo_threshold_is_a_watermark_and_seen_empty_is_not_a_fault() {
        let threshold = FifoSnapshot {
            over_threshold: true,
            ..FifoSnapshot::default()
        };
        assert!(!fifo_has_hard_fault(threshold, FifoStatusPolicy::Legacy));
        assert!(startup_high_water_separately_accounted(
            threshold,
            true,
            FifoStatusPolicy::Legacy
        ));
        assert!(!startup_high_water_separately_accounted(
            threshold,
            false,
            FifoStatusPolicy::Legacy
        ));
        let overflow = FifoSnapshot {
            overflow: true,
            ..threshold
        };
        assert!(fifo_has_hard_fault(overflow, FifoStatusPolicy::Legacy));
        assert!(!startup_high_water_separately_accounted(
            overflow,
            true,
            FifoStatusPolicy::Legacy
        ));
        let underflow = FifoSnapshot {
            seen_empty: true,
            ..threshold
        };
        assert!(!fifo_has_hard_fault(underflow, FifoStatusPolicy::Legacy));
        assert!(startup_high_water_separately_accounted(
            underflow,
            true,
            FifoStatusPolicy::Legacy
        ));
    }

    #[test]
    fn v29_treats_bit31_as_recoverable_high_water() {
        let almost_full = FifoSnapshot {
            depth_words: 16_000,
            overflow: true,
            ..FifoSnapshot::default()
        };
        assert!(!fifo_has_hard_fault(almost_full, FifoStatusPolicy::V29));
        assert!(fifo_requires_drain(almost_full, FifoStatusPolicy::V29));
        assert!(!fifo_requires_drain(
            FifoSnapshot {
                depth_words: 0,
                ..almost_full
            },
            FifoStatusPolicy::V29
        ));
    }

    #[test]
    fn v29_exception_does_not_leak_into_v30_legacy_compatibility() {
        let identity = |firmware_minor| SaturnIdentity {
            product_id: 1,
            pcb_version: 2,
            software_id: 1,
            firmware_major: 1,
            firmware_minor,
            clock_mask: 0,
            user_version: 0,
        };
        assert_eq!(
            FifoStatusPolicy::for_identity(&identity(27)),
            FifoStatusPolicy::Legacy
        );
        assert_eq!(
            FifoStatusPolicy::for_identity(&identity(29)),
            FifoStatusPolicy::V29
        );
        assert_eq!(
            FifoStatusPolicy::for_identity(&identity(30)),
            FifoStatusPolicy::Legacy
        );
        assert_eq!(
            FifoStatusPolicy::for_identity(&identity(31)),
            FifoStatusPolicy::Legacy
        );
    }

    #[test]
    fn bit29_is_a_seen_empty_observation_even_after_depth_recovers() {
        let empty = FifoSnapshot {
            depth_words: 0,
            seen_empty: true,
            ..FifoSnapshot::default()
        };
        assert!(!fifo_has_hard_fault(empty, FifoStatusPolicy::V29));
        let nonempty = FifoSnapshot {
            depth_words: 1,
            ..empty
        };
        assert!(!fifo_has_hard_fault(nonempty, FifoStatusPolicy::V29));
        assert!(!fifo_has_hard_fault(nonempty, FifoStatusPolicy::Legacy));
        let mut stats = RxCaptureStats::default();
        stats.observe_startup_fifo(nonempty, FifoStatusPolicy::Legacy);
        assert_eq!(stats.fifo_empty_observations, 1);
        assert_eq!(stats.fifo_startup_empty_observations, 1);
        assert!(!stats.fifo_startup_underflow);
    }

    #[test]
    fn fifo_stats_separate_v29_conditions_from_hard_faults() {
        let mut stats = RxCaptureStats::default();
        stats.observe_fifo(
            FifoSnapshot {
                depth_words: 0,
                overflow: true,
                seen_empty: true,
                ..FifoSnapshot::default()
            },
            FifoStatusPolicy::V29,
        );
        assert_eq!(stats.fifo_almost_full, 1);
        assert_eq!(stats.fifo_empty_observations, 1);
        assert_eq!(stats.fifo_overflows, 0);
        assert_eq!(stats.fifo_underflows, 0);
    }

    #[test]
    fn allocated_dma_buffer_has_page_alignment() {
        let buffer = AlignedBuffer::new(DMA_MAX_READ_BYTES).unwrap();
        assert_eq!(buffer.ptr.as_ptr() as usize % DMA_ALIGNMENT, 0);
    }

    #[test]
    fn bounded_rx_pool_reclaims_oldest_unread_buffer() {
        let pool = OperationalRxBufferPool::new(2, false).unwrap();
        let (first, dropped) = pool.acquire_for_reader().unwrap();
        assert_eq!(dropped, 0);
        pool.publish(FilledRxBuffer {
            buffer: first,
            len: 4096,
            sequence: 0,
            completed_at: Instant::now(),
            observed_at: Instant::now(),
            #[cfg(feature = "managed-puresignal")]
            feedback_scope: None,
            #[cfg(feature = "managed-puresignal")]
            host_loss_before: false,
        });
        let (second, dropped) = pool.acquire_for_reader().unwrap();
        assert_eq!(dropped, 0);
        pool.publish(FilledRxBuffer {
            buffer: second,
            len: 8192,
            sequence: 1,
            completed_at: Instant::now(),
            observed_at: Instant::now(),
            #[cfg(feature = "managed-puresignal")]
            feedback_scope: None,
            #[cfg(feature = "managed-puresignal")]
            host_loss_before: false,
        });

        let (reclaimed, dropped) = pool.acquire_for_reader().unwrap();
        assert_eq!(dropped, 4096);
        pool.publish(FilledRxBuffer {
            buffer: reclaimed,
            len: 16_384,
            sequence: 2,
            completed_at: Instant::now(),
            observed_at: Instant::now(),
            #[cfg(feature = "managed-puresignal")]
            feedback_scope: None,
            #[cfg(feature = "managed-puresignal")]
            host_loss_before: false,
        });
        assert_eq!(pool.ready_len(), 2);
        assert_eq!(pool.try_take_ready().unwrap().sequence, 1);
        assert_eq!(pool.try_take_ready().unwrap().sequence, 2);
    }

    #[test]
    fn parser_resynchronizes_after_a_host_discontinuity() {
        let frame = test_frame();
        let mut parser = DdcStreamParser::new(direct_ddc_rate_word());
        let mut iq_samples = Vec::new();
        parser.feed(&frame[..32], &mut iq_samples).unwrap();
        parser.mark_host_discontinuity();
        parser.feed(&frame, &mut iq_samples).unwrap();
        assert_eq!(parser.stats.host_discontinuities, 1);
        assert_eq!(parser.stats.frames, 1);
        assert_eq!(parser.stats.header_errors, 0);
    }

    /// Pure parser benchmark: no devices, WDSP calls, scheduling or RF access.
    /// Run the same test in release mode on baseline and candidate revisions.
    #[test]
    #[ignore = "explicit CPU benchmark; do not run during a live quality soak"]
    fn benchmark_ddc_parser() {
        use std::hint::black_box;
        let frame = test_frame();
        let stream = frame.repeat(32_768); // continuous, complete 72-byte frames
        for discard in [false, true] {
            for bytes in [4096, 8192, 16384, 32768] {
                for trial in 0..3 {
                    let mut parser = DdcStreamParser::new(direct_ddc_rate_word());
                    let mut iq = Vec::with_capacity(DMA_MAX_READ_BYTES / 4);
                    let started = Instant::now();
                    for _ in 0..16 {
                        for chunk in stream.chunks(bytes) {
                            iq.clear();
                            if discard {
                                parser.feed_discard(black_box(chunk)).unwrap();
                            } else {
                                parser.feed(black_box(chunk), &mut iq).unwrap();
                                black_box(&iq);
                            }
                        }
                    }
                    let elapsed_ns = started.elapsed().as_nanos();
                    assert_eq!(parser.stats.frames, 32_768 * 16);
                    assert_eq!(parser.stats.samples, 32_768 * 16 * 8);
                    assert_eq!(parser.stats.header_errors, 0);
                    assert!(parser.pending.is_empty());
                    println!("ddc_parser discard={discard} bytes={bytes} trial={trial} input_bytes={} elapsed_ns={elapsed_ns}", stream.len() * 16);
                    black_box(parser.stats);
                }
            }
        }
    }
}
