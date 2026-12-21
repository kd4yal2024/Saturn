use std::collections::VecDeque;
use std::io;
use std::net::TcpStream;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::raw::{c_int, c_ulong};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tungstenite::error::Error as WsError;
use tungstenite::Message;

use crate::display_spectrum::SpectrumRow;
use crate::sync_ext::MutexExt;

use super::*;

#[derive(Clone, Debug)]
pub(crate) enum OutboundMessage {
    #[cfg(feature = "managed-puresignal")]
    PsCorrection {
        text: Arc<str>,
        enqueued: Instant,
    },
    #[cfg(feature = "managed-puresignal")]
    RfSpectrum {
        text: Arc<str>,
        enqueued: Instant,
    },
    Text(String),
    SafetyText(String),
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    TransactionText(String),
    Close,
    IqFrame {
        receiver: u32,
        sample_rate: u32,
        iq_samples: Vec<f32>,
    },
    FullRateIqFrame {
        receiver: u32,
        sample_rate: u32,
        iq_samples: Vec<f32>,
    },
    TxIqFrame {
        receiver: u32,
        sample_rate: u32,
        iq_samples: Vec<f32>,
    },
    AudioFrame {
        receiver: u32,
        sample_rate: u32,
        channels: u32,
        audio_samples: Vec<f32>,
        sequence: u32,
    },
    OpusAudioFrame {
        receiver: u32,
        sample_rate: u32,
        channels: u32,
        packet: Arc<[u8]>,
        sequence: u32,
    },
    /// Server-computed WAN display row. `sequence` is 0 while queued and is
    /// assigned per client when the writer takes the row under credit.
    SpectrumRow {
        row: Arc<SpectrumRow>,
        sequence: u32,
        credit_blocked: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutboundClass {
    Safety,
    Control,
    Audio,
    FullRateIq,
    Display,
}

impl OutboundClass {
    pub(crate) fn records_enqueue_to_write_latency(self) -> bool {
        matches!(self, Self::Safety | Self::Control)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum IqDropReason {
    QueueOverflow = 0,
    RequeueOverflow = 1,
    SendError = 2,
    FlushError = 3,
    ConnectionClosed = 4,
    ExpiredRxEpoch = 5,
}

impl OutboundMessage {
    pub(crate) fn class(&self) -> OutboundClass {
        match self {
            #[cfg(feature = "managed-puresignal")]
            Self::RfSpectrum { .. } | Self::PsCorrection { .. } => OutboundClass::Display,
            Self::Close => OutboundClass::Safety,
            Self::SafetyText(_) => OutboundClass::Safety,
            Self::Text(_) => OutboundClass::Control,
            #[cfg(feature = "offline-puresignal-owner-adapters")]
            Self::TransactionText(_) => OutboundClass::Control,
            Self::AudioFrame { .. } | Self::OpusAudioFrame { .. } => OutboundClass::Audio,
            Self::FullRateIqFrame { .. } => OutboundClass::FullRateIq,
            Self::IqFrame { .. } | Self::TxIqFrame { .. } | Self::SpectrumRow { .. } => {
                OutboundClass::Display
            }
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        match self {
            #[cfg(feature = "managed-puresignal")]
            Self::RfSpectrum { text, .. } | Self::PsCorrection { text, .. } => text.len(),
            Self::Close => 0,
            Self::Text(text) | Self::SafetyText(text) => text.len(),
            #[cfg(feature = "offline-puresignal-owner-adapters")]
            Self::TransactionText(text) => text.len(),
            Self::IqFrame { iq_samples, .. }
            | Self::FullRateIqFrame { iq_samples, .. }
            | Self::TxIqFrame { iq_samples, .. } => {
                64 + iq_samples.len() * std::mem::size_of::<f32>()
            }
            Self::AudioFrame { audio_samples, .. } => {
                64 + audio_samples.len() * std::mem::size_of::<f32>()
            }
            Self::OpusAudioFrame { packet, .. } => 64 + packet.len(),
            Self::SpectrumRow { row, .. } => 64 + row.codes.len(),
        }
    }

    pub(crate) fn audio_frame_count(&self) -> usize {
        match self {
            Self::AudioFrame {
                audio_samples,
                channels,
                ..
            } => audio_samples.len() / usize::try_from((*channels).max(1)).unwrap_or(2),
            Self::OpusAudioFrame { .. } => 960,
            _ => 0,
        }
    }

    pub(crate) fn audio_sample_rate(&self) -> u32 {
        match self {
            Self::AudioFrame { sample_rate, .. } | Self::OpusAudioFrame { sample_rate, .. } => {
                *sample_rate
            }
            _ => 0,
        }
    }

    pub(crate) fn with_audio_sequence(mut self, sequence: u32) -> Self {
        match &mut self {
            Self::AudioFrame {
                sequence: frame_sequence,
                ..
            }
            | Self::OpusAudioFrame {
                sequence: frame_sequence,
                ..
            } => *frame_sequence = sequence,
            _ => {}
        }
        self
    }
}

/// An RX publication is valid only within the managed owner's applied epoch.
#[derive(Clone, Debug)]
pub(crate) struct RxMediaStamp {
    epoch: Arc<AtomicU64>,
    id: u64,
    pub(crate) timing: Option<crate::rx_audio_trace::Anchor>,
    pub(crate) scope: crate::rx_audio_trace::ClientScope,
}

impl RxMediaStamp {
    #[cfg(feature = "managed-puresignal")]
    pub(crate) fn new(epoch: Arc<AtomicU64>, id: u64) -> Self {
        Self {
            epoch,
            id,
            timing: None,
            scope: crate::rx_audio_trace::ClientScope::default(),
        }
    }

    #[cfg(feature = "managed-puresignal")]
    pub(crate) fn with_timing(mut self, timing: crate::rx_audio_trace::Anchor) -> Self {
        self.timing = Some(timing);
        self
    }

    pub(crate) fn trace(
        &self,
        stage: &'static str,
        elapsed: Duration,
        detail: u64,
        incident: bool,
    ) {
        if let Some(anchor) = &self.timing {
            anchor.trace.record_scoped(
                stage,
                Instant::now(),
                elapsed,
                anchor.stream_epoch,
                anchor.iq_position,
                detail,
                incident,
                self.scope,
            );
        }
    }

    pub(crate) fn current(&self) -> bool {
        self.id != 0 && self.epoch.load(Ordering::Acquire) == self.id
    }
}

impl PartialEq for RxMediaStamp {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && Arc::ptr_eq(&self.epoch, &other.epoch)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct QueuedOutbound {
    pub(crate) message: OutboundMessage,
    pub(crate) class: OutboundClass,
    pub(crate) enqueued_at: Instant,
    pub(crate) estimated_bytes: usize,
    pub(crate) audio_frames: usize,
    // Text is immutable while queued (including requeue). Parse once instead
    // of allocating a key for every existing item on every queue scan.
    control_key: Option<String>,
    rx_stamp: Option<RxMediaStamp>,
}

impl QueuedOutbound {
    pub(crate) fn new(message: OutboundMessage) -> Self {
        let class = message.class();
        let estimated_bytes = message.estimated_bytes();
        let audio_frames = message.audio_frame_count();
        let control_key = control_coalesce_key(&message);
        Self {
            message,
            class,
            enqueued_at: Instant::now(),
            estimated_bytes,
            audio_frames,
            control_key,
            rx_stamp: None,
        }
    }
}

#[derive(Default, Clone, Debug)]
pub(crate) struct ClientSchedulerStatsDelta {
    pub(crate) safety_latencies_us: Vec<u64>,
    pub(crate) control_latencies_us: Vec<u64>,
    pub(crate) display_replaced: u64,
    pub(crate) display_dropped: u64,
    pub(crate) control_replaced: u64,
    pub(crate) control_dropped: u64,
    pub(crate) audio_dropped: u64,
    pub(crate) audio_panic_drain: u64,
    pub(crate) send_blocked_ms: u64,
    pub(crate) outbound_high_watermark_bytes: u64,
    pub(crate) tcp_outq_high_watermark_bytes: u64,
    pub(crate) safety_queue_depth_overflow: u64,
    pub(crate) control_queue_high_watermark: u64,
}

#[derive(Default, Debug)]
pub(crate) struct ClientSchedulerStatsInner {
    pub(crate) safety_latencies_us: Vec<u64>,
    pub(crate) control_latencies_us: Vec<u64>,
    pub(crate) display_replaced: u64,
    pub(crate) display_dropped: u64,
    pub(crate) control_replaced: u64,
    pub(crate) control_dropped: u64,
    pub(crate) audio_dropped: u64,
    pub(crate) audio_panic_drain: u64,
    pub(crate) send_blocked_ms: u64,
    pub(crate) outbound_high_watermark_bytes: u64,
    pub(crate) tcp_outq_high_watermark_bytes: u64,
    pub(crate) safety_queue_depth_overflow: u64,
    pub(crate) control_queue_high_watermark: u64,
}

#[derive(Default, Debug)]
pub(crate) struct ClientSchedulerStats {
    pub(crate) inner: Mutex<ClientSchedulerStatsInner>,
}

impl ClientSchedulerStats {
    pub(crate) fn record_write(&self, class: OutboundClass, latency: Duration) {
        if !class.records_enqueue_to_write_latency() {
            return;
        }
        let latency_us = latency.as_micros().min(u128::from(u64::MAX)) as u64;
        let mut inner = self.inner.lock_unpoisoned();
        match class {
            OutboundClass::Safety => inner.safety_latencies_us.push(latency_us),
            OutboundClass::Control => inner.control_latencies_us.push(latency_us),
            OutboundClass::Audio | OutboundClass::FullRateIq | OutboundClass::Display => {}
        }
    }

    pub(crate) fn record_display_replaced(&self) {
        self.inner.lock_unpoisoned().display_replaced += 1;
    }

    pub(crate) fn record_display_dropped(&self) {
        self.inner.lock_unpoisoned().display_dropped += 1;
    }

    pub(crate) fn record_control_replaced(&self) {
        self.inner.lock_unpoisoned().control_replaced += 1;
    }

    pub(crate) fn record_control_dropped(&self) {
        self.inner.lock_unpoisoned().control_dropped += 1;
    }

    pub(crate) fn record_audio_dropped(&self, count: u64) {
        self.inner.lock_unpoisoned().audio_dropped += count;
    }

    pub(crate) fn record_audio_panic_drain(&self) {
        self.inner.lock_unpoisoned().audio_panic_drain += 1;
    }

    pub(crate) fn record_send_blocked(&self, duration: Duration) {
        self.inner.lock_unpoisoned().send_blocked_ms += duration.as_millis().max(1) as u64;
    }

    pub(crate) fn record_high_watermark(&self, bytes: usize) {
        let mut inner = self.inner.lock_unpoisoned();
        inner.outbound_high_watermark_bytes = inner.outbound_high_watermark_bytes.max(bytes as u64);
    }

    pub(crate) fn record_tcp_outq_high_watermark(&self, bytes: usize) {
        let mut inner = self.inner.lock_unpoisoned();
        inner.tcp_outq_high_watermark_bytes = inner.tcp_outq_high_watermark_bytes.max(bytes as u64);
    }

    pub(crate) fn record_safety_queue_depth_overflow(&self) {
        self.inner.lock_unpoisoned().safety_queue_depth_overflow += 1;
    }

    pub(crate) fn record_control_queue_high_watermark(&self, depth: usize) {
        let mut inner = self.inner.lock_unpoisoned();
        inner.control_queue_high_watermark = inner.control_queue_high_watermark.max(depth as u64);
    }

    pub(crate) fn drain(&self) -> ClientSchedulerStatsDelta {
        let mut inner = self.inner.lock_unpoisoned();
        ClientSchedulerStatsDelta {
            safety_latencies_us: std::mem::take(&mut inner.safety_latencies_us),
            control_latencies_us: std::mem::take(&mut inner.control_latencies_us),
            display_replaced: std::mem::take(&mut inner.display_replaced),
            display_dropped: std::mem::take(&mut inner.display_dropped),
            control_replaced: std::mem::take(&mut inner.control_replaced),
            control_dropped: std::mem::take(&mut inner.control_dropped),
            audio_dropped: std::mem::take(&mut inner.audio_dropped),
            audio_panic_drain: std::mem::take(&mut inner.audio_panic_drain),
            send_blocked_ms: std::mem::take(&mut inner.send_blocked_ms),
            outbound_high_watermark_bytes: std::mem::take(&mut inner.outbound_high_watermark_bytes),
            tcp_outq_high_watermark_bytes: std::mem::take(&mut inner.tcp_outq_high_watermark_bytes),
            safety_queue_depth_overflow: std::mem::take(&mut inner.safety_queue_depth_overflow),
            control_queue_high_watermark: std::mem::take(&mut inner.control_queue_high_watermark),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FullRateIqTransportSnapshot {
    pub(crate) drops_by_reason: [u64; 6],
    pub(crate) last_drop_epoch_ms: u64,
    pub(crate) in_flight: u64,
    pub(crate) enqueued_deliveries_total: u64,
    pub(crate) written_deliveries_total: u64,
    pub(crate) dropped_deliveries_total: u64,
    pub(crate) dropped_deliveries_interval: u64,
    pub(crate) queue_high_watermark: u64,
    pub(crate) stall_max_us: [u64; 4],
}

#[derive(Default, Debug)]
pub(crate) struct FullRateIqTransportStats {
    drops_by_reason: [AtomicU64; 6],
    #[cfg(test)]
    pub(crate) test_pause_writer_ms: AtomicU64,
    #[cfg(test)]
    pub(crate) test_writer_paused: std::sync::atomic::AtomicBool,
    last_drop_epoch_ms: AtomicU64,
    last_drop_log_ms: AtomicU64,
    in_flight: AtomicU64,
    enqueued_deliveries_total: AtomicU64,
    written_deliveries_total: AtomicU64,
    dropped_deliveries_total: AtomicU64,
    dropped_deliveries_interval: AtomicU64,
    queue_high_watermark: AtomicU64,
    stall_max_us: [AtomicU64; 4],
    last_stall_log_ms: AtomicU64,
}

impl FullRateIqTransportStats {
    // Process-lifetime wall-time maxima, shared across clients. These include
    // descheduling; they are not CPU time or end-to-end delivery latency.
    fn record_stall_timing(&self, kind: usize, elapsed: Duration) {
        let us = elapsed.as_micros().min(u128::from(u64::MAX)) as u64;
        self.stall_max_us[kind].fetch_max(us, Ordering::Relaxed);
        if us < 50_000 {
            return;
        }
        let epoch_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let previous = self.last_stall_log_ms.load(Ordering::Relaxed);
        if epoch_ms.saturating_sub(previous) >= 1000
            && self
                .last_stall_log_ms
                .compare_exchange(previous, epoch_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            let phase = [
                "iq_queue_wait",
                "iq_pending",
                "writer_loop_gap",
                "socket_call",
            ][kind];
            eprintln!("saturn-bridge: transport stall observation phase={phase} elapsed_us={us} epoch_ms={epoch_ms} (wall time; logs limited to 1/s)");
        }
    }

    fn record_enqueued(&self, queue_depth: usize) {
        self.enqueued_deliveries_total
            .fetch_add(1, Ordering::Relaxed);
        self.queue_high_watermark
            .fetch_max(queue_depth as u64, Ordering::Relaxed);
    }

    fn record_written(&self) {
        self.written_deliveries_total
            .fetch_add(1, Ordering::Relaxed);
    }

    fn record_dropped(&self, count: u64, reason: IqDropReason) {
        if count == 0 {
            return;
        }
        let epoch_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.drops_by_reason[reason as usize].fetch_add(count, Ordering::Relaxed);
        self.last_drop_epoch_ms
            .fetch_max(epoch_ms, Ordering::Relaxed);
        // Keep exact counters, but bound logging during a sustained overflow.
        let last_log = self.last_drop_log_ms.load(Ordering::Relaxed);
        if epoch_ms.saturating_sub(last_log) >= 1000
            && self
                .last_drop_log_ms
                .compare_exchange(last_log, epoch_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            eprintln!("saturn-bridge: IQ delivery drop reason={reason:?} count={count} epoch_ms={epoch_ms} (logs limited to 1/s; counters exact)");
        }
        self.dropped_deliveries_total
            .fetch_add(count, Ordering::Relaxed);
        self.dropped_deliveries_interval
            .fetch_add(count, Ordering::Relaxed);
    }

    pub(crate) fn snapshot_and_drain_interval(&self) -> FullRateIqTransportSnapshot {
        FullRateIqTransportSnapshot {
            drops_by_reason: std::array::from_fn(|i| {
                self.drops_by_reason[i].load(Ordering::Relaxed)
            }),
            last_drop_epoch_ms: self.last_drop_epoch_ms.load(Ordering::Relaxed),
            in_flight: self.in_flight.load(Ordering::Relaxed),
            enqueued_deliveries_total: self.enqueued_deliveries_total.load(Ordering::Relaxed),
            written_deliveries_total: self.written_deliveries_total.load(Ordering::Relaxed),
            dropped_deliveries_total: self.dropped_deliveries_total.load(Ordering::Relaxed),
            dropped_deliveries_interval: self
                .dropped_deliveries_interval
                .swap(0, Ordering::Relaxed),
            queue_high_watermark: self.queue_high_watermark.load(Ordering::Relaxed),
            stall_max_us: std::array::from_fn(|i| self.stall_max_us[i].load(Ordering::Relaxed)),
        }
    }
}

/// Process-lifetime WAN spectrum-row counters, shared across clients.
#[derive(Default, Debug)]
pub(crate) struct SpectrumTransportStats {
    pub(crate) enqueued: AtomicU64,
    pub(crate) replaced: AtomicU64,
    pub(crate) dropped_stale: AtomicU64,
    pub(crate) credit_blocked: AtomicU64,
    pub(crate) probes: AtomicU64,
    pub(crate) written: AtomicU64,
    pub(crate) bytes_written: AtomicU64,
    pub(crate) acks: AtomicU64,
    pub(crate) in_flight_max: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SpectrumTransportSnapshot {
    pub(crate) enqueued: u64,
    pub(crate) replaced: u64,
    pub(crate) dropped_stale: u64,
    pub(crate) credit_blocked: u64,
    pub(crate) probes: u64,
    pub(crate) written: u64,
    pub(crate) bytes_written: u64,
    pub(crate) acks: u64,
    pub(crate) in_flight_max: u64,
}

impl SpectrumTransportStats {
    pub(crate) fn snapshot(&self) -> SpectrumTransportSnapshot {
        SpectrumTransportSnapshot {
            enqueued: self.enqueued.load(Ordering::Relaxed),
            replaced: self.replaced.load(Ordering::Relaxed),
            dropped_stale: self.dropped_stale.load(Ordering::Relaxed),
            credit_blocked: self.credit_blocked.load(Ordering::Relaxed),
            probes: self.probes.load(Ordering::Relaxed),
            written: self.written.load(Ordering::Relaxed),
            bytes_written: self.bytes_written.load(Ordering::Relaxed),
            acks: self.acks.load(Ordering::Relaxed),
            in_flight_max: self.in_flight_max.load(Ordering::Relaxed),
        }
    }
}

pub(crate) const SPECTRUM_CREDIT_WINDOW: u32 = 2;
pub(crate) const SPECTRUM_DEGRADED_CREDIT_WINDOW: u32 = 4;
pub(crate) const SPECTRUM_ACK_STALL: Duration = Duration::from_secs(2);
pub(crate) const SPECTRUM_PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// End-to-end display credit for one media socket. The bridge's TIOCOUTQ
/// check sees only the loopback hop to the same-origin proxy, so rows could
/// otherwise pile up in proxy and WAN TCP buffers. Rows count as in flight
/// when the writer takes them, never at enqueue, so a row replaced in the
/// latest-wins slot cannot leak credit.
#[derive(Debug, Default)]
pub(crate) struct SpectrumCredit {
    written_seq: u32,
    acked_seq: u32,
    last_progress_at: Option<Instant>,
    last_probe_at: Option<Instant>,
    degraded: bool,
}

impl SpectrumCredit {
    pub(crate) fn in_flight(&self) -> u32 {
        self.written_seq.wrapping_sub(self.acked_seq)
    }

    /// Returns the sequence for the next row, or `None` while out of credit.
    /// After an ack stall, one probe row per second is allowed and the window
    /// widens so a lost ack degrades the display instead of freezing it.
    fn try_take(&mut self, now: Instant, stats: &SpectrumTransportStats) -> Option<u32> {
        let window = if self.degraded {
            SPECTRUM_DEGRADED_CREDIT_WINDOW
        } else {
            SPECTRUM_CREDIT_WINDOW
        };
        if self.in_flight() >= window {
            let stalled = self
                .last_progress_at
                .is_none_or(|at| now.saturating_duration_since(at) >= SPECTRUM_ACK_STALL);
            let probe_due = self
                .last_probe_at
                .is_none_or(|at| now.saturating_duration_since(at) >= SPECTRUM_PROBE_INTERVAL);
            if !(stalled && probe_due) {
                return None;
            }
            self.degraded = true;
            self.last_probe_at = Some(now);
            stats.probes.fetch_add(1, Ordering::Relaxed);
        } else if self.in_flight() == 0 {
            self.last_progress_at = Some(now);
        }
        self.written_seq = self.written_seq.wrapping_add(1);
        stats
            .in_flight_max
            .fetch_max(u64::from(self.in_flight()), Ordering::Relaxed);
        Some(self.written_seq)
    }

    /// Return credit for a row the codec refused before writing any of it.
    fn unwind(&mut self, sequence: u32) {
        if sequence != 0 && sequence == self.written_seq {
            self.written_seq = self.written_seq.wrapping_sub(1);
        }
    }

    pub(crate) fn ack(&mut self, sequence: u32, now: Instant) -> bool {
        let advances = (sequence.wrapping_sub(self.acked_seq) as i32) > 0;
        let written = (self.written_seq.wrapping_sub(sequence) as i32) >= 0;
        if !(advances && written) {
            return false;
        }
        self.acked_seq = sequence;
        self.last_progress_at = Some(now);
        self.degraded = false;
        true
    }
}

#[derive(Debug)]
pub(crate) struct OutboundQueues {
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    pub(crate) transactions: VecDeque<QueuedOutbound>,
    pub(crate) safety: VecDeque<QueuedOutbound>,
    pub(crate) control: VecDeque<QueuedOutbound>,
    pub(crate) audio: VecDeque<QueuedOutbound>,
    pub(crate) full_rate_iq: VecDeque<QueuedOutbound>,
    pub(crate) display: Option<QueuedOutbound>,
    pub(crate) native_display: Option<QueuedOutbound>,
    pub(crate) queued_bytes: usize,
    pub(crate) audio_queued_frames: usize,
    pub(crate) audio_sequence: u32,
    audio_generation: u64,
    wan_pcm: Option<Box<rx_pcm::WanPcm>>,
    audio_codec: &'static str,
    audio_format: (u32, u32),
    latest_audio_stamp: Option<RxMediaStamp>,
    pub(crate) writer_started: bool,
    pub(crate) spectrum_credit: SpectrumCredit,
}

impl Default for OutboundQueues {
    fn default() -> Self {
        Self {
            #[cfg(feature = "offline-puresignal-owner-adapters")]
            transactions: VecDeque::new(),
            safety: VecDeque::new(),
            control: VecDeque::new(),
            audio: VecDeque::new(),
            full_rate_iq: VecDeque::new(),
            display: None,
            native_display: None,
            queued_bytes: 0,
            audio_queued_frames: 0,
            audio_sequence: 0,
            audio_generation: 1,
            wan_pcm: None,
            audio_codec: "",
            audio_format: (0, 0),
            latest_audio_stamp: None,
            writer_started: false,
            spectrum_credit: SpectrumCredit::default(),
        }
    }
}

// The single RX producer owns the filter while shaping this packet. A
// concurrent stop or codec change invalidates both its state and its output.
pub(super) struct PcmPacket {
    generation: u64,
    pub(super) filter: Option<Box<rx_pcm::WanPcm>>,
}

#[derive(Debug)]
pub(crate) struct ClientOutbound {
    client_id: AtomicU64,
    pub(crate) queues: Mutex<OutboundQueues>,
    pub(crate) stats: ClientSchedulerStats,
    full_rate_iq_stats: Arc<FullRateIqTransportStats>,
    spectrum_stats: Arc<SpectrumTransportStats>,
}

impl ClientOutbound {
    /// Dedicated bounded FIFO. Never latest-wins/coalesced or evicted by
    /// telemetry/safety churn. Full means explicit session revocation/close.
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    pub(crate) fn enqueue_transaction_reply(&self, text: String) -> bool {
        let mut queues = self.queues.lock_unpoisoned();
        if queues.transactions.len() >= 64 {
            return false;
        }
        let item = QueuedOutbound::new(OutboundMessage::TransactionText(text));
        queues.queued_bytes = queues.queued_bytes.saturating_add(item.estimated_bytes);
        queues.transactions.push_back(item);
        true
    }
    #[cfg(test)]
    pub(crate) fn new() -> Arc<Self> {
        Self::new_with_full_rate_iq_stats(Arc::new(FullRateIqTransportStats::default()))
    }

    #[cfg(test)]
    pub(crate) fn new_with_full_rate_iq_stats(
        full_rate_iq_stats: Arc<FullRateIqTransportStats>,
    ) -> Arc<Self> {
        Self::new_with_transport_stats(
            full_rate_iq_stats,
            Arc::new(SpectrumTransportStats::default()),
        )
    }

    pub(crate) fn new_with_transport_stats(
        full_rate_iq_stats: Arc<FullRateIqTransportStats>,
        spectrum_stats: Arc<SpectrumTransportStats>,
    ) -> Arc<Self> {
        Arc::new(Self {
            client_id: AtomicU64::new(0),
            queues: Mutex::new(OutboundQueues::default()),
            stats: ClientSchedulerStats::default(),
            full_rate_iq_stats,
            spectrum_stats,
        })
    }

    pub(crate) fn set_client_id(&self, id: u64) {
        let _ = self
            .client_id
            .compare_exchange(0, id, Ordering::AcqRel, Ordering::Acquire);
    }

    pub(crate) fn diagnostic_stamp(&self) -> Option<RxMediaStamp> {
        self.queues
            .try_lock()
            .ok()?
            .latest_audio_stamp
            .clone()
            .filter(RxMediaStamp::current)
    }

    pub(crate) fn advance_audio_capture_generation(&self) {
        let mut queues = self.queues.lock_unpoisoned();
        queues.wan_pcm = None;
        queues.audio_generation = queues.audio_generation.wrapping_add(1).max(1);
        queues.latest_audio_stamp = None;
    }

    pub(crate) fn mark_writer_started(&self) {
        self.queues.lock_unpoisoned().writer_started = true;
    }

    pub(crate) fn clear_audio(&self) {
        let mut queues = self.queues.lock_unpoisoned();
        queues.wan_pcm = None;
        queues.audio_generation = queues.audio_generation.wrapping_add(1).max(1);
        queues.latest_audio_stamp = None;
        let dropped = queues.audio.len() as u64;
        let bytes = queues
            .audio
            .iter()
            .map(|item| item.estimated_bytes)
            .sum::<usize>();
        queues.audio.clear();
        queues.audio_queued_frames = 0;
        queues.queued_bytes = queues.queued_bytes.saturating_sub(bytes);
        if dropped > 0 {
            self.stats.record_audio_dropped(dropped);
        }
    }

    pub(crate) fn enqueue(&self, message: OutboundMessage) -> u64 {
        self.enqueue_rx(message, None)
    }

    pub(super) fn take_pcm_packet(&self) -> PcmPacket {
        let mut queues = self.queues.lock_unpoisoned();
        PcmPacket {
            generation: queues.audio_generation,
            filter: queues.wan_pcm.take(),
        }
    }

    pub(crate) fn enqueue_rx(&self, message: OutboundMessage, stamp: Option<RxMediaStamp>) -> u64 {
        self.enqueue_with_pcm(message, stamp, None)
    }

    pub(super) fn enqueue_with_pcm(
        &self,
        mut message: OutboundMessage,
        mut stamp: Option<RxMediaStamp>,
        pcm: Option<PcmPacket>,
    ) -> u64 {
        let class = message.class();
        let mut dropped = 0;
        let mut queues = self.queues.lock_unpoisoned();

        if class == OutboundClass::Audio {
            if let Some(packet) = pcm {
                if packet.generation != queues.audio_generation
                    || stamp.as_ref().is_some_and(|s| !s.current())
                {
                    self.stats.record_audio_dropped(1);
                    return 1;
                }
                queues.wan_pcm = packet.filter;
                if matches!(&message, OutboundMessage::AudioFrame { audio_samples, .. } if audio_samples.is_empty())
                {
                    return 0;
                }
            } else {
                queues.wan_pcm = None;
            }
            let codec = if matches!(message, OutboundMessage::OpusAudioFrame { .. }) {
                "opus"
            } else {
                "pcm"
            };
            let format = match &message {
                OutboundMessage::AudioFrame {
                    sample_rate,
                    channels,
                    ..
                }
                | OutboundMessage::OpusAudioFrame {
                    sample_rate,
                    channels,
                    ..
                } => (*sample_rate, *channels),
                _ => (0, 0),
            };
            if queues.audio_codec != codec || queues.audio_format != format {
                queues.audio_codec = codec;
                queues.audio_format = format;
                queues.audio_generation = queues.audio_generation.wrapping_add(1).max(1);
            }
            if let Some(stamp) = &mut stamp {
                stamp.scope = crate::rx_audio_trace::ClientScope {
                    client_id: self.client_id.load(Ordering::Acquire),
                    codec_generation: queues.audio_generation,
                    owner_epoch: stamp.id,
                    codec,
                };
            }
            queues.latest_audio_stamp = stamp.as_ref().filter(|s| s.timing.is_some()).cloned();
            queues.audio_sequence = queues.audio_sequence.wrapping_add(1).max(1);
            message = message.with_audio_sequence(queues.audio_sequence);
            if let Some(stamp) = &stamp {
                stamp.trace(
                    "audio_queue",
                    Duration::ZERO,
                    u64::from(queues.audio_sequence),
                    false,
                );
            }
        }

        let mut item = QueuedOutbound::new(message);
        item.rx_stamp = stamp;
        #[cfg(feature = "managed-puresignal")]
        if matches!(item.message, OutboundMessage::PsCorrection { .. }) {
            queues.queued_bytes = queues.queued_bytes.saturating_add(item.estimated_bytes);
            if let Some(old) = queues.native_display.replace(item) {
                queues.queued_bytes = queues.queued_bytes.saturating_sub(old.estimated_bytes);
                self.stats.record_display_replaced();
            }
            self.stats.record_high_watermark(queues.queued_bytes);
            return 0;
        }
        match item.class {
            OutboundClass::Safety => {
                if let Some(key) = safety_coalesce_key(&item.message) {
                    if let Some(position) = queues.safety.iter().position(|queued| {
                        safety_coalesce_key(&queued.message) == Some(key.clone())
                    }) {
                        let old = std::mem::replace(&mut queues.safety[position], item);
                        queues.queued_bytes = queues
                            .queued_bytes
                            .saturating_sub(old.estimated_bytes)
                            .saturating_add(queues.safety[position].estimated_bytes);
                        self.stats.record_high_watermark(queues.queued_bytes);
                        return 0;
                    }
                }
                if queues.safety.len() >= MAX_SAFETY_QUEUE_MESSAGES {
                    if let Some(old) = queues.safety.pop_front() {
                        queues.queued_bytes =
                            queues.queued_bytes.saturating_sub(old.estimated_bytes);
                        dropped += 1;
                        self.stats.record_safety_queue_depth_overflow();
                    }
                }
                queues.queued_bytes = queues.queued_bytes.saturating_add(item.estimated_bytes);
                queues.safety.push_back(item);
                if queues.writer_started && queues.safety.len() > 1 {
                    self.stats.record_safety_queue_depth_overflow();
                    eprintln!(
                        "saturn-bridge: safety outbound queue depth is {}",
                        queues.safety.len()
                    );
                }
            }
            OutboundClass::Control => {
                if let Some(key) = item.control_key.as_ref() {
                    if let Some(position) = queues
                        .control
                        .iter()
                        .position(|queued| queued.control_key.as_ref() == Some(key))
                    {
                        let old = std::mem::replace(&mut queues.control[position], item);
                        queues.queued_bytes = queues
                            .queued_bytes
                            .saturating_sub(old.estimated_bytes)
                            .saturating_add(queues.control[position].estimated_bytes);
                        self.stats.record_control_replaced();
                        self.stats.record_high_watermark(queues.queued_bytes);
                        return 1;
                    }
                }
                queues.queued_bytes = queues.queued_bytes.saturating_add(item.estimated_bytes);
                queues.control.push_back(item);
                // The control budget is for control messages. Raw IQ, audio and
                // display have their own limits and must not evict control state.
                let mut control_bytes = control_queue_bytes(&queues);
                while queues.control.len() > MAX_CONTROL_QUEUE_MESSAGES
                    || control_bytes > MAX_CONTROL_QUEUE_BYTES
                {
                    let Some(old) = queues.control.pop_front() else {
                        break;
                    };
                    control_bytes = control_bytes.saturating_sub(old.estimated_bytes);
                    queues.queued_bytes = queues.queued_bytes.saturating_sub(old.estimated_bytes);
                    dropped += 1;
                    self.stats.record_control_dropped();
                }
                self.stats
                    .record_control_queue_high_watermark(queues.control.len());
            }
            OutboundClass::Audio => {
                dropped += self.enqueue_audio_locked(&mut queues, item);
            }
            OutboundClass::FullRateIq => {
                while queues.full_rate_iq.len() >= MAX_FULL_RATE_IQ_QUEUE_MESSAGES {
                    let Some(old) = queues.full_rate_iq.pop_front() else {
                        break;
                    };
                    queues.queued_bytes = queues.queued_bytes.saturating_sub(old.estimated_bytes);
                    dropped += 1;
                    self.full_rate_iq_stats
                        .record_dropped(1, IqDropReason::QueueOverflow);
                }
                queues.queued_bytes = queues.queued_bytes.saturating_add(item.estimated_bytes);
                queues.full_rate_iq.push_back(item);
                self.full_rate_iq_stats
                    .record_enqueued(queues.full_rate_iq.len());
            }
            OutboundClass::Display => {
                if matches!(item.message, OutboundMessage::SpectrumRow { .. }) {
                    self.spectrum_stats.enqueued.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(old) = queues.display.replace(item) {
                    queues.queued_bytes = queues.queued_bytes.saturating_sub(old.estimated_bytes);
                    dropped += 1;
                    self.stats.record_display_replaced();
                    if matches!(old.message, OutboundMessage::SpectrumRow { .. }) {
                        self.spectrum_stats.replaced.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if let Some(display) = queues.display.as_ref() {
                    queues.queued_bytes =
                        queues.queued_bytes.saturating_add(display.estimated_bytes);
                }
            }
        }
        self.stats.record_high_watermark(queues.queued_bytes);
        dropped
    }

    pub(crate) fn enqueue_audio_locked(
        &self,
        queues: &mut OutboundQueues,
        item: QueuedOutbound,
    ) -> u64 {
        let is_opus = matches!(item.message, OutboundMessage::OpusAudioFrame { .. });
        let max_frames = if is_opus {
            // Four 20 ms packets keep a slow socket from replaying stale RX audio.
            (item.message.audio_sample_rate() as usize / 50) * 4
        } else {
            max_audio_queued_frames(item.message.audio_sample_rate())
        };
        let mut dropped = 0;

        if !is_opus && queues.audio_queued_frames >= max_frames && !queues.audio.is_empty() {
            dropped += queues.audio.len() as u64;
            self.stats.record_audio_panic_drain();
            self.stats.record_audio_dropped(queues.audio.len() as u64);
            queues.audio.clear();
            queues.audio_queued_frames = 0;
            queues.queued_bytes = queued_bytes_without_audio(queues);
        }

        while queues.audio_queued_frames.saturating_add(item.audio_frames) > max_frames {
            if let Some(old) = queues.audio.pop_front() {
                queues.audio_queued_frames =
                    queues.audio_queued_frames.saturating_sub(old.audio_frames);
                queues.queued_bytes = queues.queued_bytes.saturating_sub(old.estimated_bytes);
                dropped += 1;
                self.stats.record_audio_dropped(1);
            } else {
                break;
            }
        }

        queues.audio_queued_frames = queues.audio_queued_frames.saturating_add(item.audio_frames);
        queues.queued_bytes = queues.queued_bytes.saturating_add(item.estimated_bytes);
        queues.audio.push_back(item);
        dropped
    }

    pub(crate) fn next_message(&self, allow_bulk: bool) -> Option<QueuedOutbound> {
        let mut queues = self.queues.lock_unpoisoned();
        let item = if let Some(item) = queues.safety.pop_front() {
            Some(item)
        } else if let Some(item) = take_transaction_reply(&mut queues) {
            Some(item)
        } else if let Some(item) = queues.control.pop_front() {
            Some(item)
        } else if allow_bulk {
            if let Some(item) = queues.audio.pop_front() {
                queues.audio_queued_frames =
                    queues.audio_queued_frames.saturating_sub(item.audio_frames);
                Some(item)
            } else if let Some(item) = queues.full_rate_iq.pop_front() {
                Some(item)
            } else if let Some(item) = queues.native_display.take() {
                Some(item)
            } else {
                self.take_display_locked(&mut queues)
            }
        } else {
            None
        };
        if let Some(item) = item.as_ref() {
            queues.queued_bytes = queues.queued_bytes.saturating_sub(item.estimated_bytes);
        }
        item
    }

    /// The display slot is latest-wins. Spectrum rows additionally expire
    /// after two intervals and wait in the slot, still replaceable, while the
    /// client is out of end-to-end credit.
    fn take_display_locked(&self, queues: &mut OutboundQueues) -> Option<QueuedOutbound> {
        let Some(QueuedOutbound {
            message: OutboundMessage::SpectrumRow { row, .. },
            ..
        }) = queues.display.as_ref()
        else {
            return queues.display.take();
        };
        let now = Instant::now();
        let expired_epoch = queues
            .display
            .as_ref()
            .and_then(|item| item.rx_stamp.as_ref())
            .is_some_and(|stamp| !stamp.current());
        if expired_epoch || row.is_stale(now) {
            if let Some(old) = queues.display.take() {
                queues.queued_bytes = queues.queued_bytes.saturating_sub(old.estimated_bytes);
            }
            self.spectrum_stats
                .dropped_stale
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let taken = queues.spectrum_credit.try_take(now, &self.spectrum_stats);
        let Some(QueuedOutbound {
            message:
                OutboundMessage::SpectrumRow {
                    sequence,
                    credit_blocked,
                    ..
                },
            ..
        }) = queues.display.as_mut()
        else {
            unreachable!("display slot held a spectrum row");
        };
        match taken {
            Some(next) => {
                *sequence = next;
                queues.display.take()
            }
            None => {
                if !*credit_blocked {
                    *credit_blocked = true;
                    self.spectrum_stats
                        .credit_blocked
                        .fetch_add(1, Ordering::Relaxed);
                }
                None
            }
        }
    }

    pub(crate) fn record_spectrum_ack(&self, sequence: u32) {
        if self
            .queues
            .lock_unpoisoned()
            .spectrum_credit
            .ack(sequence, Instant::now())
        {
            self.spectrum_stats.acks.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    pub(crate) fn spectrum_stats_snapshot(&self) -> SpectrumTransportSnapshot {
        self.spectrum_stats.snapshot()
    }

    #[cfg(test)]
    pub(crate) fn spectrum_in_flight(&self) -> u32 {
        self.queues.lock_unpoisoned().spectrum_credit.in_flight()
    }

    pub(crate) fn requeue_front(&self, item: QueuedOutbound) {
        let mut queues = self.queues.lock_unpoisoned();
        #[cfg(feature = "managed-puresignal")]
        if matches!(item.message, OutboundMessage::PsCorrection { .. }) {
            // A newer diagnostic snapshot wins over an unwritten old one.
            if queues.native_display.is_none() {
                queues.queued_bytes = queues.queued_bytes.saturating_add(item.estimated_bytes);
                queues.native_display = Some(item);
            } else {
                self.stats.record_display_dropped();
            }
            return;
        }
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        if matches!(item.message, OutboundMessage::TransactionText(_)) {
            // One writer may have a permitted reply in flight while producers
            // fill all 64 slots. Retain that one extra in-flight item on retry.
            queues.queued_bytes = queues.queued_bytes.saturating_add(item.estimated_bytes);
            queues.transactions.push_front(item);
            return;
        }
        if let OutboundMessage::SpectrumRow { sequence, .. } = &item.message {
            // The codec refused the row before writing it: return its credit
            // and never let an older row displace a newer queued one.
            queues.spectrum_credit.unwind(*sequence);
            if queues.display.is_some() {
                self.spectrum_stats.replaced.fetch_add(1, Ordering::Relaxed);
                return;
            }
            let mut item = item;
            if let OutboundMessage::SpectrumRow { sequence, .. } = &mut item.message {
                *sequence = 0;
            }
            queues.queued_bytes = queues.queued_bytes.saturating_add(item.estimated_bytes);
            queues.display = Some(item);
            self.stats.record_high_watermark(queues.queued_bytes);
            return;
        }
        queues.queued_bytes = queues.queued_bytes.saturating_add(item.estimated_bytes);
        match item.class {
            OutboundClass::Safety => queues.safety.push_front(item),
            OutboundClass::Control => {
                queues.control.push_front(item);
                let mut control_bytes = control_queue_bytes(&queues);
                while queues.control.len() > MAX_CONTROL_QUEUE_MESSAGES
                    || control_bytes > MAX_CONTROL_QUEUE_BYTES
                {
                    let Some(old) = queues.control.pop_back() else {
                        break;
                    };
                    control_bytes = control_bytes.saturating_sub(old.estimated_bytes);
                    queues.queued_bytes = queues.queued_bytes.saturating_sub(old.estimated_bytes);
                    self.stats.record_control_dropped();
                }
                self.stats
                    .record_control_queue_high_watermark(queues.control.len());
            }
            OutboundClass::Audio => {
                queues.audio_queued_frames =
                    queues.audio_queued_frames.saturating_add(item.audio_frames);
                queues.audio.push_front(item);
            }
            OutboundClass::FullRateIq => {
                queues.full_rate_iq.push_front(item);
                while queues.full_rate_iq.len() > MAX_FULL_RATE_IQ_QUEUE_MESSAGES {
                    let Some(old) = queues.full_rate_iq.pop_back() else {
                        break;
                    };
                    queues.queued_bytes = queues.queued_bytes.saturating_sub(old.estimated_bytes);
                    self.full_rate_iq_stats
                        .record_dropped(1, IqDropReason::RequeueOverflow);
                }
            }
            OutboundClass::Display => {
                if let Some(old) = queues.display.replace(item) {
                    queues.queued_bytes = queues.queued_bytes.saturating_sub(old.estimated_bytes);
                    self.stats.record_display_dropped();
                }
            }
        }
        self.stats.record_high_watermark(queues.queued_bytes);
    }

    pub(crate) fn record_bulk_send_drop(&self, class: OutboundClass, reason: IqDropReason) {
        match class {
            OutboundClass::Audio => self.stats.record_audio_dropped(1),
            OutboundClass::FullRateIq => self.full_rate_iq_stats.record_dropped(1, reason),
            OutboundClass::Display => self.stats.record_display_dropped(),
            OutboundClass::Control => self.stats.record_control_dropped(),
            OutboundClass::Safety => {}
        }
    }

    pub(crate) fn record_write(&self, class: OutboundClass, latency: Duration) {
        if class == OutboundClass::FullRateIq {
            self.full_rate_iq_stats.record_written();
        }
        self.stats.record_write(class, latency);
    }

    pub(crate) fn record_spectrum_written(&self, bytes: usize) {
        self.spectrum_stats.written.fetch_add(1, Ordering::Relaxed);
        self.spectrum_stats
            .bytes_written
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub(crate) fn record_send_blocked(&self, duration: Duration) {
        self.stats.record_send_blocked(duration);
    }

    pub(crate) fn record_tcp_outq_high_watermark(&self, bytes: usize) {
        self.stats.record_tcp_outq_high_watermark(bytes);
    }

    pub(crate) fn drain_stats(&self) -> ClientSchedulerStatsDelta {
        self.stats.drain()
    }

    pub(crate) fn queued_bytes(&self) -> u64 {
        self.queues.lock_unpoisoned().queued_bytes as u64
    }

    pub(crate) fn full_rate_iq_queue_depth(&self) -> u64 {
        self.queues.lock_unpoisoned().full_rate_iq.len() as u64
    }
}

impl Drop for ClientOutbound {
    fn drop(&mut self) {
        let pending = self.queues.lock_unpoisoned().full_rate_iq.len() as u64;
        self.full_rate_iq_stats
            .record_dropped(pending, IqDropReason::ConnectionClosed);
    }
}

fn take_transaction_reply(queues: &mut OutboundQueues) -> Option<QueuedOutbound> {
    #[cfg(feature = "offline-puresignal-owner-adapters")]
    {
        queues.transactions.pop_front()
    }
    #[cfg(not(feature = "offline-puresignal-owner-adapters"))]
    {
        let _ = queues;
        None
    }
}
pub(crate) const MAX_SAFETY_QUEUE_MESSAGES: usize = 16;
pub(crate) const MAX_CONTROL_QUEUE_MESSAGES: usize = 256;
pub(crate) const MAX_CONTROL_QUEUE_BYTES: usize = 256 * 1024;
pub(crate) const MAX_FULL_RATE_IQ_QUEUE_MESSAGES: usize = 4;

fn safety_coalesce_key(message: &OutboundMessage) -> Option<String> {
    match message {
        OutboundMessage::Close => Some("close".to_string()),
        OutboundMessage::SafetyText(text) => tci_text_coalesce_key(text),
        _ => None,
    }
}

fn control_coalesce_key(message: &OutboundMessage) -> Option<String> {
    match message {
        OutboundMessage::Text(text) => tci_text_coalesce_key(text),
        _ => None,
    }
}

fn tci_text_coalesce_key(text: &str) -> Option<String> {
    let text = text.trim();
    // These host snapshots include generation/configuration/serial in their
    // values. Coalesce the whole snapshot, including its bundled mode report.
    // Transaction receipts and media authority edges use their own FIFO.
    for name in [
        "saturn_tx_owner",
        "saturn_ps_auto_att",
        "saturn_tx_audio_drops",
    ] {
        if text.starts_with(&format!("{name}:")) {
            return Some(name.to_string());
        }
    }
    if text.matches(';').count() > 1 {
        return None;
    }
    let text = text.strip_suffix(';').unwrap_or(text);
    let (name, rest) = text.split_once(':')?;
    // Input edges carry press identity. Coalescing could reorder an old
    // release around a later press, so preserve their FIFO order.
    if name == "saturn_ptt" {
        return None;
    }
    if name.is_empty() || rest.is_empty() {
        return None;
    }
    let args: Vec<&str> = rest.split(',').collect();
    if name == "tx_fault" && args.len() >= 2 {
        return Some(format!("{name}:{},{}", args[0], args[1]));
    }
    if matches!(name, "remote_backpressure" | "remote_tx_uplink") {
        return Some(name.to_string());
    }
    if args.len() == 1 {
        Some(name.to_string())
    } else {
        Some(format!("{name}:{}", args[..args.len() - 1].join(",")))
    }
}

pub(crate) fn max_audio_queued_frames(sample_rate_hz: u32) -> usize {
    let sample_rate = usize::try_from(sample_rate_hz.max(8_000)).unwrap_or(48_000);
    (sample_rate / 4).max(1)
}

pub(crate) fn apply_rx_volume_to_transport(samples: &mut [f32], volume_db: f64) {
    let volume_db = volume_db.clamp(-40.0, 12.0);
    let gain = if volume_db <= -39.5 {
        0.0
    } else {
        10.0f64.powf(0.05 * volume_db) as f32
    };
    for sample in samples {
        *sample = (*sample * gain).clamp(-1.0, 1.0);
    }
}

pub(super) fn shape_stateless_rx_audio(
    samples: &[f32],
    source_rate_hz: u32,
    source_channels: u32,
    target_rate_hz: u32,
    target_channels: u32,
) -> Vec<f32> {
    let source_channels = usize::try_from(source_channels.clamp(1, 2)).unwrap_or(2);
    let target_channels = usize::try_from(target_channels.clamp(1, 2)).unwrap_or(2);
    let source_rate_hz = source_rate_hz.clamp(8_000, 48_000);
    let target_rate_hz = target_rate_hz.clamp(8_000, source_rate_hz);
    debug_assert_ne!(
        (source_rate_hz, target_rate_hz),
        (48_000, 12_000),
        "use the streaming PCM decimator"
    );
    let source_frames = samples.len() / source_channels;
    if source_frames == 0 {
        return Vec::new();
    }

    if source_rate_hz == target_rate_hz && source_channels == target_channels {
        return samples.to_vec();
    }

    let target_frames =
        ((source_frames as u64 * target_rate_hz as u64) / source_rate_hz as u64).max(1) as usize;
    let mut output = Vec::with_capacity(target_frames * target_channels);
    for frame in 0..target_frames {
        let src = (frame as f64 * source_rate_hz as f64) / target_rate_hz as f64;
        let lo = src.floor() as usize;
        let hi = (lo + 1).min(source_frames - 1);
        let frac = (src - lo as f64) as f32;
        let left_lo = samples[lo * source_channels];
        let left_hi = samples[hi * source_channels];
        let left = left_lo + (left_hi - left_lo) * frac;
        let right = if source_channels > 1 {
            let right_lo = samples[lo * source_channels + 1];
            let right_hi = samples[hi * source_channels + 1];
            right_lo + (right_hi - right_lo) * frac
        } else {
            left
        };

        if target_channels == 1 {
            output.push((left + right) * 0.5);
        } else {
            output.push(left);
            output.push(right);
        }
    }

    output
}

pub(crate) fn effective_rx_audio_transport_profile(
    requested_rate_hz: u32,
    requested_channels: u32,
    source_rate_hz: u32,
    rate_cap_hz: u32,
    channel_cap: u32,
) -> (u32, u32) {
    let source_rate_hz = source_rate_hz.clamp(8_000, 48_000);
    let rate_cap_hz = rate_cap_hz.clamp(8_000, source_rate_hz);
    let requested_rate_hz = requested_rate_hz.clamp(8_000, source_rate_hz);
    let rate_hz = requested_rate_hz.min(rate_cap_hz);
    let channels = requested_channels.clamp(1, 2).min(channel_cap.clamp(1, 2));
    (rate_hz, channels)
}

pub(crate) fn display_frame_interval_for_limit(limit_hz: u16) -> Duration {
    if limit_hz == 0 {
        Duration::ZERO
    } else {
        Duration::from_nanos(1_000_000_000u64 / u64::from(limit_hz))
    }
}

/// Bytes held by the control queue alone.
fn control_queue_bytes(queues: &OutboundQueues) -> usize {
    queues.control.iter().map(|item| item.estimated_bytes).sum()
}

pub(crate) fn queued_bytes_without_audio(queues: &OutboundQueues) -> usize {
    let safety = queues
        .safety
        .iter()
        .map(|item| item.estimated_bytes)
        .sum::<usize>();
    let control = queues
        .control
        .iter()
        .map(|item| item.estimated_bytes)
        .sum::<usize>();
    let display = queues
        .display
        .as_ref()
        .map(|item| item.estimated_bytes)
        .unwrap_or(0);
    let display = display
        + queues
            .native_display
            .as_ref()
            .map(|item| item.estimated_bytes)
            .unwrap_or(0);
    let full_rate_iq = queues
        .full_rate_iq
        .iter()
        .map(|item| item.estimated_bytes)
        .sum::<usize>();
    safety
        .saturating_add(control)
        .saturating_add(full_rate_iq)
        .saturating_add(display)
}

pub(crate) fn percentile_us(samples: &mut [u64], percentile: usize) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let index = ((samples.len() - 1) * percentile.min(100)).div_ceil(100);
    samples[index]
}

pub(crate) const BULK_TCP_OUTQ_LIMIT_BYTES: usize = 64 * 1024;

pub(crate) const BULK_BACKPRESSURE_PAUSE_MS: u64 = 10;

#[cfg(target_os = "linux")]
pub(crate) const TIOCOUTQ: c_ulong = 0x5411;

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

pub(crate) fn client_wants_outbound_message(
    client: &ClientConnection,
    message: &OutboundMessage,
    tx_media_priority_active: bool,
) -> bool {
    // Lane awareness: text goes only to control-lane clients (or
    // legacy non-Phase-42 clients); binary RX frames go only to media-lane
    // clients (or legacy non-Phase-42 clients). Sending text on a media
    // socket or binary on a control socket would be rejected by the
    // browser-side adapter as a protocol violation.
    //
    // While TX media priority is active, binary RX (IQ + audio) is additionally
    // suppressed on the media lane to protect uplink mic traffic. Bounded TX
    // baseband display frames remain available, not full-rate RX or feedback.
    // The bridge derives this from TX intent/armed/
    // keyed state; when it returns to false the suppression lifts automatically.
    //
    // Before the in-band session_lane command arrives, the lane declared by
    // the websocket request path (connect_lane_hint) applies, so broadcasts
    // never race the declaration onto the wrong lane.
    let lane = client
        .state
        .split
        .as_ref()
        .and_then(|m| m.lane)
        .or(client.state.connect_lane_hint);
    match message {
        OutboundMessage::Close => true,
        #[cfg(feature = "managed-puresignal")]
        OutboundMessage::RfSpectrum { .. } | OutboundMessage::PsCorrection { .. } => {
            lane != Some(SplitSocketKind::Media)
        }
        OutboundMessage::Text(_) | OutboundMessage::SafetyText(_) => {
            lane != Some(SplitSocketKind::Media)
        }
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        OutboundMessage::TransactionText(_) => lane != Some(SplitSocketKind::Media),
        OutboundMessage::IqFrame { .. } => {
            lane != Some(SplitSocketKind::Control)
                && client.state.iq_stream_enabled
                && !tx_media_priority_active
        }
        OutboundMessage::TxIqFrame { .. } => {
            lane != Some(SplitSocketKind::Control)
                && client.state.iq_stream_enabled
                && tx_media_priority_active
        }
        // A WAN spectrum client never also receives the full-rate stream it
        // opted out of; every other client keeps raw IQ byte-for-byte.
        OutboundMessage::FullRateIqFrame { .. } => {
            lane != Some(SplitSocketKind::Control)
                && client.state.iq_stream_enabled
                && !tx_media_priority_active
                && client.state.display_mode == DisplayMode::RawIq
        }
        OutboundMessage::SpectrumRow { row, .. } => {
            lane != Some(SplitSocketKind::Control)
                && client.state.iq_stream_enabled
                && !tx_media_priority_active
                && client.state.display_mode.spectrum_group()
                    == Some((row.fft_size, row.interval.as_millis() as u32))
        }
        OutboundMessage::AudioFrame { .. } | OutboundMessage::OpusAudioFrame { .. } => {
            lane != Some(SplitSocketKind::Control)
                && client.state.audio_stream_enabled
                && !tx_media_priority_active
        }
    }
}

/// Demand probes ignore TX priority: the backend keeps its stream state
/// across TX so RX display resumes without renegotiation.
pub(crate) fn client_receives_raw_iq(client: &ClientConnection) -> bool {
    let probe = OutboundMessage::FullRateIqFrame {
        receiver: 0,
        sample_rate: 0,
        iq_samples: Vec::new(),
    };
    client_wants_outbound_message(client, &probe, false)
}

pub(crate) fn client_receives_display_spectrum(client: &ClientConnection) -> bool {
    let probe = OutboundMessage::IqFrame {
        receiver: 0,
        sample_rate: 0,
        iq_samples: Vec::new(),
    };
    client.state.display_mode.spectrum_group().is_some()
        && client_wants_outbound_message(client, &probe, false)
}

pub(crate) fn bulk_allowed_for_tcp_outq(tcp_outq_bytes: usize) -> bool {
    tcp_outq_bytes < BULK_TCP_OUTQ_LIMIT_BYTES
}

#[cfg(target_os = "linux")]
pub(crate) fn tcp_outq_bytes(stream: &TcpStream) -> io::Result<usize> {
    let mut bytes: c_int = 0;
    let result = unsafe { ioctl(stream.as_raw_fd(), TIOCOUTQ, &mut bytes) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(bytes.max(0) as usize)
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn tcp_outq_bytes(_stream: &TcpStream) -> io::Result<usize> {
    Ok(0)
}

// At most one library-owned message is outstanding per socket. A successful
// flush means handed to the transport, not acknowledged by the browser.
pub(crate) struct BufferedSender {
    outbound: Arc<ClientOutbound>,
    pending: Option<QueuedOutbound>,
    pending_since: Option<Instant>,
    general_drop_count: Option<Arc<AtomicU64>>,
}

impl BufferedSender {
    pub(crate) fn new(outbound: Arc<ClientOutbound>) -> Self {
        Self {
            outbound,
            pending: None,
            pending_since: None,
            general_drop_count: None,
        }
    }

    pub(crate) fn with_drop_counter(outbound: Arc<ClientOutbound>, drops: Arc<AtomicU64>) -> Self {
        let mut sender = Self::new(outbound);
        sender.general_drop_count = Some(drops);
        sender
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn record_writer_loop_gap(&self, elapsed: Duration) {
        self.outbound
            .full_rate_iq_stats
            .record_stall_timing(2, elapsed);
    }

    fn observe_pending(&self) {
        if self
            .pending
            .as_ref()
            .is_some_and(|item| item.class == OutboundClass::FullRateIq)
        {
            if let Some(started) = self.pending_since {
                self.outbound
                    .full_rate_iq_stats
                    .record_stall_timing(1, started.elapsed());
            }
        }
    }

    fn take_pending(&mut self) -> Option<QueuedOutbound> {
        self.observe_pending();
        let item = self.pending.take()?;
        self.pending_since = None;
        if item.class == OutboundClass::FullRateIq {
            self.outbound
                .full_rate_iq_stats
                .in_flight
                .fetch_sub(1, Ordering::Relaxed);
        }
        Some(item)
    }

    fn complete(&mut self) -> bool {
        let Some(item) = self.take_pending() else {
            return false;
        };
        if item.class == OutboundClass::Audio {
            if let Some(stamp) = &item.rx_stamp {
                let sequence = match &item.message {
                    OutboundMessage::AudioFrame { sequence, .. }
                    | OutboundMessage::OpusAudioFrame { sequence, .. } => *sequence,
                    _ => 0,
                };
                let age = item.enqueued_at.elapsed();
                stamp.trace(
                    "audio_write_complete",
                    age,
                    u64::from(sequence),
                    age.as_millis() > 120,
                );
            }
        }
        self.outbound
            .record_write(item.class, item.enqueued_at.elapsed());
        if matches!(item.message, OutboundMessage::SpectrumRow { .. }) {
            self.outbound.record_spectrum_written(item.estimated_bytes);
        }
        matches!(item.message, OutboundMessage::Close)
    }

    fn fail(&mut self, reason: IqDropReason) {
        if let Some(item) = self.take_pending() {
            self.outbound.record_bulk_send_drop(item.class, reason);
            if let Some(drops) = &self.general_drop_count {
                drops.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn send<S: io::Read + io::Write>(
        &mut self,
        ws: &mut tungstenite::WebSocket<S>,
        item: QueuedOutbound,
    ) -> Result<bool, WsError> {
        assert!(
            self.pending.is_none(),
            "flush the library-owned frame before sending another"
        );
        #[cfg(test)]
        if item.class == OutboundClass::FullRateIq {
            let stats = &self.outbound.full_rate_iq_stats;
            let pause_ms = stats.test_pause_writer_ms.swap(0, Ordering::AcqRel);
            if pause_ms != 0 {
                stats.test_writer_paused.store(true, Ordering::Release);
                std::thread::sleep(Duration::from_millis(pause_ms));
                stats.test_writer_paused.store(false, Ordering::Release);
            }
        }
        if item.rx_stamp.as_ref().is_some_and(|stamp| !stamp.current()) {
            self.outbound
                .record_bulk_send_drop(item.class, IqDropReason::ExpiredRxEpoch);
            if let Some(drops) = &self.general_drop_count {
                drops.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(false);
        }
        if item.class == OutboundClass::FullRateIq {
            self.outbound
                .full_rate_iq_stats
                .record_stall_timing(0, item.enqueued_at.elapsed());
            self.outbound
                .full_rate_iq_stats
                .in_flight
                .fetch_add(1, Ordering::Relaxed);
        }
        self.pending = Some(item);
        self.pending_since = Some(Instant::now());
        let started = Instant::now();
        let result = send_outbound(ws, &self.pending.as_ref().unwrap().message);
        self.outbound
            .full_rate_iq_stats
            .record_stall_timing(3, started.elapsed());
        match result {
            Ok(()) => Ok(self.complete()),
            Err(WsError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(WsError::WriteBufferFull(_)) => {
                // Unlike WouldBlock, the codec explicitly did not accept this
                // message. It is safe to return it to the application queue.
                let item = self.take_pending().unwrap();
                self.outbound.requeue_front(item);
                Err(WsError::Io(io::ErrorKind::WouldBlock.into()))
            }
            Err(error) => {
                self.fail(IqDropReason::SendError);
                Err(error)
            }
        }
    }

    pub(crate) fn flush<S: io::Read + io::Write>(
        &mut self,
        ws: &mut tungstenite::WebSocket<S>,
    ) -> Result<bool, WsError> {
        self.observe_pending();
        let started = Instant::now();
        let result = ws.flush();
        self.outbound
            .full_rate_iq_stats
            .record_stall_timing(3, started.elapsed());
        match result {
            Ok(()) => Ok(self.complete()),
            Err(WsError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                self.outbound.record_send_blocked(Duration::from_millis(2));
                Ok(false)
            }
            Err(error) => {
                self.fail(IqDropReason::FlushError);
                Err(error)
            }
        }
    }
}

impl Drop for BufferedSender {
    fn drop(&mut self) {
        self.fail(IqDropReason::ConnectionClosed);
    }
}

pub(crate) fn send_outbound<S: io::Read + io::Write>(
    websocket: &mut tungstenite::WebSocket<S>,
    message: &OutboundMessage,
) -> Result<(), WsError> {
    match message {
        OutboundMessage::Close => websocket.send(Message::Close(None)),
        #[cfg(feature = "managed-puresignal")]
        OutboundMessage::RfSpectrum { text, enqueued }
        | OutboundMessage::PsCorrection { text, enqueued } => {
            if enqueued.elapsed() > Duration::from_millis(250) {
                return Ok(());
            }
            websocket.send(Message::Text(text.to_string().into()))
        }
        OutboundMessage::Text(text) | OutboundMessage::SafetyText(text) => {
            websocket.send(Message::Text(text.clone().into()))
        }
        #[cfg(feature = "offline-puresignal-owner-adapters")]
        OutboundMessage::TransactionText(text) => {
            websocket.send(Message::Text(text.clone().into()))
        }
        OutboundMessage::IqFrame {
            receiver,
            sample_rate,
            iq_samples,
        } => websocket.send(Message::Binary(
            build_tci_iq_frame(*receiver, *sample_rate, iq_samples).into(),
        )),
        OutboundMessage::FullRateIqFrame {
            receiver,
            sample_rate,
            iq_samples,
        } => websocket.send(Message::Binary(
            build_tci_iq_frame(*receiver, *sample_rate, iq_samples).into(),
        )),
        OutboundMessage::TxIqFrame {
            receiver,
            sample_rate,
            iq_samples,
        } => websocket.send(Message::Binary(
            build_tci_tx_iq_frame(*receiver, *sample_rate, iq_samples).into(),
        )),
        OutboundMessage::AudioFrame {
            receiver,
            sample_rate,
            channels,
            audio_samples,
            sequence,
        } => websocket.send(Message::Binary(
            build_tci_audio_frame(*receiver, *sample_rate, *channels, audio_samples, *sequence)
                .into(),
        )),
        OutboundMessage::OpusAudioFrame {
            receiver,
            sample_rate,
            channels,
            packet,
            sequence,
        } => websocket.send(Message::Binary(
            build_tci_opus_audio_frame(*receiver, *sample_rate, *channels, packet, *sequence)
                .into(),
        )),
        OutboundMessage::SpectrumRow { row, sequence, .. } => websocket.send(Message::Binary(
            build_tci_spectrum_row_frame(row, *sequence).into(),
        )),
    }
}

#[cfg(test)]
mod control_key_tests {
    use super::*;

    #[cfg(feature = "offline-puresignal-owner-adapters")]
    #[test]
    fn telemetry_flood_uses_latest_slots_without_consuming_receipt_capacity() {
        let out = ClientOutbound::new();
        for n in 0..1000 {
            out.enqueue(OutboundMessage::Text(format!(
                "saturn_tx_owner:shared,{n},Active,1,2,tci,false,none;saturn_ps_mode:0,2,auto;"
            )));
            out.enqueue(OutboundMessage::Text(format!(
                "saturn_ps_auto_att:0,1,2,7200000,true,stable,12,12,{n},3,true;"
            )));
        }
        let q = out.queues.lock_unpoisoned();
        assert_eq!(q.control.len(), 2);
        assert!(q.transactions.is_empty());
        assert!(
            matches!(&q.control[0].message, OutboundMessage::Text(t) if t.contains("shared,999,"))
        );
        drop(q);
        for _ in 0..64 {
            assert!(out.enqueue_transaction_reply("tx_config:0,1,applied,2;".into()));
        }
        assert!(!out.enqueue_transaction_reply("tx_config:0,2,applied,3;".into()));
    }
    #[test]
    fn cached_control_scan_matches_original_scan_and_queue_order() {
        let outbound = ClientOutbound::new();
        let mut reference: VecDeque<OutboundMessage> = VecDeque::new();
        for round in 0..4 {
            let mut texts: Vec<String> = (0..280)
                .map(|index| format!("rx_eq_band:0,{index},{round};"))
                .collect();
            texts.extend([
                format!("vfo:0,0,{round};"),
                format!("vfo:0,1,{round};"),
                format!("rx_filter_band:0,50,{};", 3000 + round),
                format!("rx_filter_band:0,100,{};", 3000 + round),
                format!("tx_fault:0,watchdog,{round};"),
                format!("remote_backpressure:{round};"),
                format!("remote_tx_uplink:{round};"),
                "vfo:0,0,1;vfo:0,1,2;".into(),
                "ready;".into(),
                "broken:".into(),
                " : ; ".into(),
                "  rx_volume:0,0,-10;  ".into(),
                "rx_volume:0,0,-20".into(),
            ]);
            // Run the same snapshot again while it is still queued, exercising
            // both replacements and count-limit eviction with the legacy scan.
            texts.extend(texts.clone());
            for text in texts {
                let message = OutboundMessage::Text(text);
                let key = control_coalesce_key(&message);
                let position = key.as_ref().and_then(|key| {
                    reference
                        .iter()
                        .position(|old| control_coalesce_key(old).as_ref() == Some(key))
                });
                let expected = if let Some(position) = position {
                    reference[position] = message.clone();
                    1
                } else {
                    reference.push_back(message.clone());
                    if reference.len() > MAX_CONTROL_QUEUE_MESSAGES {
                        reference.pop_front();
                        1
                    } else {
                        0
                    }
                };
                assert_eq!(outbound.enqueue(message), expected);
            }
            while let Some(expected) = reference.pop_front() {
                let actual = outbound.next_message(true).unwrap();
                assert_eq!(actual.control_key, control_coalesce_key(&expected));
                match (actual.message, expected) {
                    (OutboundMessage::Text(actual), OutboundMessage::Text(expected)) => {
                        assert_eq!(actual, expected)
                    }
                    _ => panic!("control text changed class"),
                }
            }
            assert!(outbound.next_message(true).is_none());
            assert_eq!(outbound.queues.lock_unpoisoned().queued_bytes, 0);
        }
    }

    #[test]
    fn requeued_control_keeps_key_and_latest_replacement() {
        let outbound = ClientOutbound::new();
        outbound.enqueue(OutboundMessage::Text("vfo:0,0,7100000;".into()));
        let item = outbound.next_message(true).unwrap();
        let enqueued_at = item.enqueued_at;
        outbound.requeue_front(item);
        {
            let queues = outbound.queues.lock_unpoisoned();
            assert_eq!(queues.control[0].enqueued_at, enqueued_at);
            assert_eq!(queues.control[0].control_key.as_deref(), Some("vfo:0,0"));
        }
        assert_eq!(
            outbound.enqueue(OutboundMessage::Text("vfo:0,0,7200000;".into())),
            1
        );
        let item = outbound.next_message(true).unwrap();
        assert!(matches!(item.message, OutboundMessage::Text(text) if text == "vfo:0,0,7200000;"));
        assert!(outbound.next_message(true).is_none());
    }
}

#[cfg(test)]
mod stall_timing_tests {
    use super::*;

    #[test]
    fn maxima_survive_interval_drains_without_changing_delivery_counters() {
        let stats = FullRateIqTransportStats::default();
        for kind in 0..4 {
            stats.record_stall_timing(kind, Duration::from_micros(100 + kind as u64));
            stats.record_stall_timing(kind, Duration::from_micros(50));
        }
        for _ in 0..2 {
            let snapshot = stats.snapshot_and_drain_interval();
            assert_eq!(snapshot.stall_max_us, [100, 101, 102, 103]);
            assert_eq!(snapshot.dropped_deliveries_total, 0);
            assert_eq!(snapshot.written_deliveries_total, 0);
        }
    }

    #[test]
    fn pending_age_is_observable_before_completion_and_does_not_include_queue_wait() {
        let stats = Arc::new(FullRateIqTransportStats::default());
        let outbound = ClientOutbound::new_with_full_rate_iq_stats(stats.clone());
        let mut item = QueuedOutbound::new(OutboundMessage::FullRateIqFrame {
            receiver: 0,
            sample_rate: 384_000,
            iq_samples: vec![0.0, 0.0],
        });
        item.enqueued_at = Instant::now() - Duration::from_secs(1);
        stats.in_flight.store(1, Ordering::Relaxed);
        let mut sender = BufferedSender::new(outbound);
        sender.pending = Some(item);
        sender.pending_since = Some(Instant::now() - Duration::from_millis(60));
        sender.observe_pending();
        let snapshot = stats.snapshot_and_drain_interval();
        assert!(snapshot.stall_max_us[1] >= 60_000);
        assert_eq!(snapshot.stall_max_us[0], 0);
        assert_eq!(snapshot.in_flight, 1);
        assert_eq!(snapshot.dropped_deliveries_total, 0);
        sender.take_pending().unwrap();
        assert!(sender.pending_since.is_none());
        assert_eq!(stats.snapshot_and_drain_interval().in_flight, 0);
        assert_eq!(stats.snapshot_and_drain_interval().stall_max_us[0], 0);
    }
}

#[cfg(test)]
mod spectrum_credit_tests {
    use super::*;

    #[test]
    fn stalled_acks_probe_once_per_second_with_a_wider_window() {
        let stats = SpectrumTransportStats::default();
        let mut credit = SpectrumCredit::default();
        let start = Instant::now();
        assert_eq!(credit.try_take(start, &stats), Some(1));
        assert_eq!(credit.try_take(start, &stats), Some(2));
        assert_eq!(
            credit.try_take(start + Duration::from_millis(1900), &stats),
            None
        );

        let stalled = start + SPECTRUM_ACK_STALL;
        assert_eq!(credit.try_take(stalled, &stats), Some(3));
        // Degraded window is 4, so one more row may go before the next probe.
        assert_eq!(credit.try_take(stalled, &stats), Some(4));
        assert_eq!(
            credit.try_take(stalled + Duration::from_millis(500), &stats),
            None
        );
        assert_eq!(
            credit.try_take(stalled + SPECTRUM_PROBE_INTERVAL, &stats),
            Some(5)
        );
        assert_eq!(stats.probes.load(Ordering::Relaxed), 2);

        // An ack restores the normal window.
        assert!(credit.ack(5, stalled + SPECTRUM_PROBE_INTERVAL));
        assert_eq!(credit.in_flight(), 0);
        let later = stalled + SPECTRUM_PROBE_INTERVAL;
        assert_eq!(credit.try_take(later, &stats), Some(6));
        assert_eq!(credit.try_take(later, &stats), Some(7));
        assert_eq!(credit.try_take(later, &stats), None);
    }

    #[test]
    fn sequence_wraps_without_breaking_credit() {
        let stats = SpectrumTransportStats::default();
        let mut credit = SpectrumCredit {
            written_seq: u32::MAX - 1,
            acked_seq: u32::MAX - 1,
            ..SpectrumCredit::default()
        };
        let now = Instant::now();
        assert_eq!(credit.try_take(now, &stats), Some(u32::MAX));
        assert_eq!(credit.try_take(now, &stats), Some(0));
        assert!(credit.ack(0, now));
        assert_eq!(credit.in_flight(), 0);
    }
}
