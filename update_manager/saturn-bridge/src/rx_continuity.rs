//! CPU-owned receive history. The acquisition thread is the sole publisher.
//! Each ring lock protects a single fixed-size copy. A reader releases it before
//! using WDSP, doing I/O, or returning samples to its caller. The producer uses
//! try_lock and accounts for a missed publication instead of waiting.

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::Instant;

use crate::config::RadioBackend;

pub(crate) const BLOCK_PAIRS: usize = 1024;
const BLOCK_FLOATS: usize = BLOCK_PAIRS * 2;
const TRIAL_PAIRS: usize = 384_000 * 5;
const MEMORY_CEILING: usize = 16 * 1024 * 1024;
const MEMORY_ENV: &str = "SATURN_RX_CONTINUITY_MAX_BYTES";
pub(crate) const REPLAY_IO_BUFFER_BYTES: usize = 8 * 1024;
const COPY_WORKSPACES_BYTES: usize =
    3 * std::mem::size_of::<[f32; BLOCK_FLOATS]>() + REPLAY_IO_BUFFER_BYTES + 192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stream {
    pub backend: RadioBackend,
    pub receiver: u8,
    pub generation: u64,
    pub epoch: u64,
    pub rate_hz: u32,
    pub center_hz: u32,
    pub epoch_evidence: EpochEvidence,
}

/// The host fence establishes the configuration command boundary. IQ formats
/// do not echo the applied RF center, and a device FIFO can contain old IQ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EpochEvidence {
    P2HostCommand,
    DirectRegisterWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    P2 { first: u32, last: u32 },
    Dma { first_read: u64, last_read: u64 },
}

impl Source {
    fn extend(self, next: Self) -> Self {
        match (self, next) {
            (Self::P2 { first, .. }, Self::P2 { last, .. }) => Self::P2 { first, last },
            (Self::Dma { first_read, .. }, Self::Dma { last_read, .. }) => Self::Dma {
                first_read,
                last_read,
            },
            _ => unreachable!("cannot merge different acquisition backends"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClockStage {
    P2SocketReceive,
    P2KernelIngress,
    DmaReadComplete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gap {
    P2MissingPackets(u32),
    P2SequenceReset,
    DmaDiscontinuity,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Input {
    pub stream: Stream,
    pub source: Source,
    pub observed: Instant,
    pub clock: ClockStage,
    pub boundary: bool,
    pub gap: Option<Gap>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Frame {
    id: u64,
    pub first_pair: u64,
    first_published_pair: u64,
    pub pairs: usize,
    pub input: Input,
}

impl Frame {
    fn end(&self) -> u64 {
        self.first_pair + self.pairs as u64
    }
}

struct Slot {
    frame: Option<Frame>,
    iq: [f32; BLOCK_FLOATS],
}

#[derive(Default)]
pub(crate) struct Counters {
    pub accepted: AtomicU64,
    pub published: AtomicU64,
    pub publication_drops: AtomicU64,
    pub p2_missing_packets: AtomicU64,
    pub p2_old_packets: AtomicU64,
    pub transition_excluded: AtomicU64,
    pub tx_excluded: AtomicU64,
    pub source_discontinuities: AtomicU64,
    pub write_max_ns: AtomicU64,
}

pub(crate) struct History {
    slots: Box<[Mutex<Slot>]>,
    // Next block ID. Release publication follows the data copy and unlock.
    head: AtomicU64,
    pub origin: Instant,
    pub(crate) audio_trace: Option<Arc<crate::rx_audio_trace::Trace>>,
    #[cfg(test)]
    pub test_pause_dsp_ms: AtomicU64,
    #[cfg(test)]
    pub test_dsp_paused: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub test_exchange_delay_ms: AtomicU64,
    pub counters: Counters,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReplayError {
    /// A reader is in the middle of a bounded copy. The caller can retry.
    Busy,
    /// The requested accepted-sample position was skipped, expired or is pending.
    Unavailable {
        first_pair: u64,
        end_pair: u64,
    },
    InvalidRange,
}

impl History {
    fn bounds(&self) -> Range<u64> {
        let head = self.head.load(Ordering::Acquire);
        head.saturating_sub(self.slots.len() as u64)..head
    }

    fn slot(&self, id: u64) -> &Mutex<Slot> {
        &self.slots[(id % self.slots.len() as u64) as usize]
    }

    fn copy(
        &self,
        id: u64,
        scratch: &mut [f32; BLOCK_FLOATS],
        first_requested_pair: u64,
    ) -> Result<Option<Frame>, ReplayError> {
        let slot = match self.slot(id).try_lock() {
            Ok(slot) => slot,
            Err(TryLockError::WouldBlock) => return Err(ReplayError::Busy),
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
        };
        let Some(frame) = slot
            .frame
            .filter(|frame| frame.id == id && frame.end() > first_requested_pair)
        else {
            return Ok(None);
        };
        scratch[..frame.pairs * 2].copy_from_slice(&slot.iq[..frame.pairs * 2]);
        Ok(Some(frame))
    }

    pub(crate) fn storage_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + std::mem::size_of_val(&*self.slots)
            + std::mem::size_of::<Publisher>()
            + COPY_WORKSPACES_BYTES
    }

    pub(crate) fn retained_bounds(&self) -> Option<Range<u64>> {
        let ids = self.bounds();
        let frame = |id| {
            self.slot(id)
                .try_lock()
                .ok()
                .and_then(|slot| slot.frame.filter(|frame| frame.id == id))
        };
        let first = ids.clone().find_map(frame)?;
        let last = ids.rev().find_map(frame)?;
        Some(first.first_pair..last.end())
    }

    /// Exact, non-retiming IQ snapshot in accepted-pair coordinates. Callback
    /// data is private scratch and always includes the historical stream tag.
    /// The sink must discard a partial result on error. A concurrently expiring
    /// interval can fail, but cannot yield a mixed or torn sample block.
    pub(crate) fn replay(
        &self,
        range: Range<u64>,
        mut sink: impl FnMut(Frame, &[f32]),
    ) -> Result<(), ReplayError> {
        if range.start >= range.end || range.end - range.start > TRIAL_PAIRS as u64 {
            return Err(ReplayError::InvalidRange);
        }
        let mut scratch = [0.0; BLOCK_FLOATS];
        let mut expected = range.start;
        let bounds = self.bounds();
        let first = self.replay_start_block(&bounds, expected);
        for id in first..bounds.end {
            // The slot header and payload share the same lock. Old headers
            // locate the range without copying any of their IQ payload.
            let Some(mut frame) = self.copy(id, &mut scratch, expected)? else {
                continue;
            };
            if frame.first_pair > expected {
                return Err(ReplayError::Unavailable {
                    first_pair: expected,
                    end_pair: frame.first_pair.min(range.end),
                });
            }
            let offset = (expected - frame.first_pair) as usize;
            let end = frame.end().min(range.end);
            frame.first_pair = expected;
            frame.pairs = (end - expected) as usize;
            if offset != 0 {
                frame.input.boundary = false;
                frame.input.gap = None;
            }
            sink(frame, &scratch[offset * 2..(offset + frame.pairs) * 2]);
            expected = end;
            if expected == range.end {
                return Ok(());
            }
        }
        Err(ReplayError::Unavailable {
            first_pair: expected,
            end_pair: range.end,
        })
    }

    fn replay_start_block(&self, bounds: &Range<u64>, first_pair: u64) -> u64 {
        let oldest = self
            .slot(bounds.start)
            .try_lock()
            .ok()
            .and_then(|slot| slot.frame.filter(|frame| frame.id == bounds.start));
        let Some(oldest) = oldest else {
            return bounds.start;
        };
        // Each block (including a failed publication) accounts for at most
        // BLOCK_PAIRS accepted pairs. A short block only makes this estimate
        // more conservative. The exact bounds and gaps are still checked under
        // each requested slot's lock.
        let whole_blocks = first_pair.saturating_sub(oldest.first_pair) / BLOCK_PAIRS as u64;
        bounds.start.saturating_add(whole_blocks).min(bounds.end)
    }
}

pub(crate) struct Publisher {
    pub history: Arc<History>,
    pending: Option<Frame>,
    iq: [f32; BLOCK_FLOATS],
    accepted: u64,
    published: u64,
}

impl Publisher {
    pub(crate) fn new() -> std::io::Result<Self> {
        let limit = match std::env::var(MEMORY_ENV) {
            Ok(value) => value
                .parse::<usize>()
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?,
            Err(std::env::VarError::NotPresent) => MEMORY_CEILING,
            Err(error) => return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, error)),
        };
        let fixed =
            std::mem::size_of::<History>() + std::mem::size_of::<Self>() + COPY_WORKSPACES_BYTES;
        let slots = limit.saturating_sub(fixed) / std::mem::size_of::<Mutex<Slot>>();
        let blocks = slots.min(TRIAL_PAIRS / BLOCK_PAIRS);
        if blocks < 2 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{MEMORY_ENV} cannot hold two IQ blocks and scratch"),
            ));
        }
        Self::with_blocks(blocks)
    }

    fn with_blocks(blocks: usize) -> std::io::Result<Self> {
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(blocks)
            .map_err(std::io::Error::other)?;
        for _ in 0..blocks {
            slots.push(Mutex::new(Slot {
                frame: None,
                iq: [0.0; BLOCK_FLOATS],
            }));
        }
        let history = Arc::new(History {
            slots: slots.into_boxed_slice(),
            head: AtomicU64::new(0),
            origin: Instant::now(),
            audio_trace: None,
            #[cfg(test)]
            test_pause_dsp_ms: AtomicU64::new(0),
            #[cfg(test)]
            test_dsp_paused: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            test_exchange_delay_ms: AtomicU64::new(0),
            counters: Counters::default(),
        });
        Ok(Self {
            history,
            pending: None,
            iq: [0.0; BLOCK_FLOATS],
            accepted: 0,
            published: 0,
        })
    }

    /// `iq` is complete CPU-readable parser output, never a borrowed DMA slot.
    /// Blocks combine adjacent inputs in the same epoch and preserve the range
    /// of native sequences and the first contributing host observation.
    pub(crate) fn push(&mut self, mut input: Input, iq: &[f32]) -> bool {
        assert!(iq.len().is_multiple_of(2));
        let started = Instant::now();
        let mut advanced = false;
        if let Some(pending) = self.pending {
            if input.stream != pending.input.stream
                || input.boundary
                || input.gap.is_some()
                || input.clock != pending.input.clock
            {
                self.flush();
                advanced = true;
            }
        }
        let mut remaining = iq;
        while !remaining.is_empty() {
            let frame = self.pending.get_or_insert_with(|| Frame {
                id: self.history.head.load(Ordering::Relaxed),
                first_pair: self.accepted,
                first_published_pair: self.published,
                pairs: 0,
                input,
            });
            let count = (BLOCK_PAIRS - frame.pairs).min(remaining.len() / 2);
            self.iq[frame.pairs * 2..(frame.pairs + count) * 2]
                .copy_from_slice(&remaining[..count * 2]);
            frame.pairs += count;
            frame.input.source = frame.input.source.extend(input.source);
            self.accepted = self
                .accepted
                .checked_add(count as u64)
                .expect("IQ position exhausted");
            self.history
                .counters
                .accepted
                .store(self.accepted, Ordering::Relaxed);
            remaining = &remaining[count * 2..];
            input.boundary = false;
            input.gap = None;
            if frame.pairs == BLOCK_PAIRS {
                self.flush();
                advanced = true;
            }
        }
        self.history
            .counters
            .write_max_ns
            .fetch_max(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        advanced
    }

    pub(crate) fn flush_if_due(&mut self) -> bool {
        let due = self
            .pending
            .is_some_and(|frame| frame.input.observed.elapsed().as_millis() >= 5);
        if due {
            self.flush();
        }
        due
    }

    pub(crate) fn flush(&mut self) {
        let Some(frame) = self.pending.take() else {
            return;
        };
        let head = frame
            .id
            .checked_add(1)
            .expect("IQ publication ID exhausted");
        let published = match self.history.slot(frame.id).try_lock() {
            Ok(mut slot) => {
                slot.iq[..frame.pairs * 2].copy_from_slice(&self.iq[..frame.pairs * 2]);
                slot.frame = Some(frame);
                self.published += frame.pairs as u64;
                self.history
                    .counters
                    .published
                    .store(self.published, Ordering::Relaxed);
                true
            }
            Err(_) => {
                self.history
                    .counters
                    .publication_drops
                    .fetch_add(frame.pairs as u64, Ordering::Relaxed);
                false
            }
        };
        if let Some(trace) = &self.history.audio_trace {
            trace.record(
                if published {
                    "iq_publish"
                } else {
                    "iq_publish_drop"
                },
                Instant::now(),
                frame.input.observed.elapsed(),
                frame.input.stream.epoch,
                frame.first_pair,
                frame.pairs as u64,
                !published,
            );
        }
        self.history.head.store(head, Ordering::Release);
    }
}

/// An independent consumer. A skipped block is charged once via the next
/// available frame's accepted position. An overrun never joins DSP history.
#[derive(Default)]
pub(crate) struct Cursor {
    next: u64,
    pub consumed: u64,
    pub skipped: u64,
    pub publication_gaps: u64,
    pub published_position: u64,
    pub position: u64,
}

impl Cursor {
    pub(crate) fn next(
        &mut self,
        history: &History,
        scratch: &mut [f32; BLOCK_FLOATS],
    ) -> Option<(Frame, bool)> {
        let bounds = history.bounds();
        self.next = self.next.max(bounds.start);
        while self.next < bounds.end {
            match history.copy(self.next, scratch, 0) {
                Err(_) => return None,
                Ok(Some(frame)) => {
                    self.next += 1;
                    let missed = frame.first_pair.saturating_sub(self.position);
                    let skipped = frame.first_published_pair - self.published_position;
                    self.skipped += skipped;
                    self.publication_gaps += missed - skipped;
                    self.consumed += frame.pairs as u64;
                    self.published_position = frame.first_published_pair + frame.pairs as u64;
                    self.position = frame.end();
                    return Some((frame, missed != 0));
                }
                Ok(None) => self.next += 1,
            }
        }
        None
    }

    pub(crate) fn jump_to_recent(&mut self, history: &History, blocks: u64) {
        self.next = self.next.max(history.bounds().end.saturating_sub(blocks));
    }

    pub(crate) fn backlog(&self, history: &History) -> u64 {
        history
            .head
            .load(Ordering::Acquire)
            .saturating_sub(self.next)
    }
}

#[derive(Default)]
pub(crate) struct P2Sequence {
    last: Option<(u32, Instant)>,
}

impl P2Sequence {
    pub(crate) fn observe(&mut self, number: u32, now: Instant) -> Result<Option<Gap>, ()> {
        let gap = if let Some((last, seen)) = self.last {
            let distance = number.wrapping_sub(last);
            match distance {
                1 => None,
                2..=0x7fff_ffff => Some(Gap::P2MissingPackets(distance - 1)),
                _ if number <= 32
                    && number != last
                    && now.saturating_duration_since(seen).as_millis() >= 100 =>
                {
                    Some(Gap::P2SequenceReset)
                }
                _ => return Err(()),
            }
        } else {
            None
        };
        self.last = Some((number, now));
        Ok(gap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    fn input(sequence: u32) -> Input {
        Input {
            stream: Stream {
                backend: RadioBackend::P2,
                receiver: 2,
                generation: 1,
                epoch: 1,
                rate_hz: 384_000,
                center_hz: 7_200_000,
                epoch_evidence: EpochEvidence::P2HostCommand,
            },
            source: Source::P2 {
                first: sequence,
                last: sequence,
            },
            observed: Instant::now(),
            clock: ClockStage::P2SocketReceive,
            boundary: false,
            gap: None,
        }
    }

    #[test]
    #[ignore = "bounded exact tail-replay benchmark"]
    fn recent_iq_window_from_full_history() {
        let mut publisher = Publisher::with_blocks(TRIAL_PAIRS / BLOCK_PAIRS).unwrap();
        let pattern: [f32; BLOCK_FLOATS] =
            std::array::from_fn(|index| f32::from_bits(0x3f80_0000 | index as u32));
        for block in 0..TRIAL_PAIRS / BLOCK_PAIRS {
            publisher.push(input(block as u32), &pattern);
        }
        let end = publisher.history.retained_bounds().unwrap().end;
        let range = end - 32_768..end - 16_384;
        let mut times = Vec::with_capacity(200);
        for _ in 0..200 {
            let begin = Instant::now();
            let mut pairs = 0;
            publisher
                .history
                .replay(range.clone(), |frame, iq| {
                    assert_eq!(frame.first_pair, range.start + pairs);
                    assert_eq!(iq.len(), BLOCK_FLOATS);
                    assert!(iq
                        .iter()
                        .zip(pattern.iter())
                        .all(|(a, b)| a.to_bits() == b.to_bits()));
                    pairs += frame.pairs as u64;
                })
                .unwrap();
            times.push(begin.elapsed().as_nanos());
            assert_eq!(pairs, range.end - range.start);
        }
        times.sort_unstable();
        println!(
            "tail_replay intervals=200 pairs=16384 p50_ns={} p95_ns={} p99_ns={} max_ns={}",
            times[99], times[189], times[197], times[199]
        );
    }

    #[test]
    fn suspended_reader_never_blocks_producer_and_missing_interval_is_exact() {
        let mut tx = Publisher::with_blocks(2).unwrap();
        let history = tx.history.clone();
        tx.push(input(0), &[0.0; BLOCK_FLOATS]);
        let (locked, held) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let reader = thread::spawn(move || {
            let slot = history.slot(0).lock().unwrap();
            locked.send(()).unwrap();
            resumed.recv().unwrap();
            assert_eq!(slot.frame.unwrap().id, 0);
            assert_eq!(slot.iq[0].to_bits(), 0.0f32.to_bits());
        });
        held.recv_timeout(Duration::from_secs(1)).unwrap();
        // One drop when wrapping onto the held slot, publication at the other
        // slot, and a cursor advance across both a retention and producer gap.
        tx.push(input(1), &[1.0; BLOCK_FLOATS]);
        tx.push(input(2), &[2.0; BLOCK_FLOATS]);
        tx.push(input(3), &[3.0; BLOCK_FLOATS]);
        let mut cursor = Cursor::default();
        let mut scratch = [0.0; BLOCK_FLOATS];
        assert!(cursor.next(&tx.history, &mut scratch).is_none());
        resume.send(()).unwrap();
        reader.join().unwrap();
        let (frame, gap) = cursor.next(&tx.history, &mut scratch).unwrap();
        assert!(gap);
        assert_eq!(frame.first_pair, 3 * BLOCK_PAIRS as u64);
        assert_eq!(cursor.skipped, 2 * BLOCK_PAIRS as u64);
        assert_eq!(cursor.publication_gaps, BLOCK_PAIRS as u64);
        assert!(scratch.iter().all(|&value| value == 3.0));
        assert_eq!(
            tx.history
                .replay(2 * BLOCK_PAIRS as u64..4 * BLOCK_PAIRS as u64, |_, _| {}),
            Err(ReplayError::Unavailable {
                first_pair: 2 * BLOCK_PAIRS as u64,
                end_pair: 3 * BLOCK_PAIRS as u64
            })
        );
        assert_eq!(
            tx.history.counters.accepted.load(Ordering::Relaxed),
            4 * BLOCK_PAIRS as u64
        );
        assert_eq!(
            tx.history.counters.published.load(Ordering::Relaxed),
            3 * BLOCK_PAIRS as u64
        );
    }

    #[test]
    fn concurrent_replay_reads_do_not_hold_slots_across_sinks() {
        let mut publisher = Publisher::with_blocks(2).unwrap();
        publisher.push(input(0), &[1.0; BLOCK_FLOATS]);
        let history = publisher.history.clone();
        let (started, suspended) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let old = thread::spawn(move || {
            history
                .replay(0..BLOCK_PAIRS as u64, |_, samples| {
                    started.send(()).unwrap();
                    resumed.recv().unwrap();
                    assert!(samples.iter().all(|&sample| sample == 1.0));
                })
                .unwrap();
        });
        suspended.recv_timeout(Duration::from_secs(1)).unwrap();
        publisher.push(input(1), &[2.0; BLOCK_FLOATS]);
        publisher.push(input(2), &[3.0; BLOCK_FLOATS]);
        let first = (2 * BLOCK_PAIRS) as u64;
        publisher
            .history
            .replay(first..first + BLOCK_PAIRS as u64, |_, samples| {
                assert!(samples.iter().all(|&sample| sample == 3.0));
            })
            .unwrap();
        assert_eq!(
            publisher
                .history
                .counters
                .publication_drops
                .load(Ordering::Relaxed),
            0
        );
        resume.send(()).unwrap();
        old.join().unwrap();
    }

    #[test]
    fn replay_is_bit_exact_across_wrap_and_preserves_source_and_epoch_boundaries() {
        let mut tx = Publisher::with_blocks(3).unwrap();
        tx.push(input(0), &[1.0; BLOCK_FLOATS]);
        tx.push(input(1), &[2.0; BLOCK_FLOATS]);
        let mut changed = input(u32::MAX);
        changed.boundary = true;
        changed.stream.epoch = 2;
        changed.stream.generation = 2;
        changed.stream.rate_hz = 192_000;
        changed.gap = Some(Gap::P2SequenceReset);
        let iq = [-0.0, f32::from_bits(0x7fc0_00ab), f32::MIN, f32::INFINITY];
        tx.push(changed, &iq);
        tx.flush();
        changed.boundary = false;
        changed.gap = None;
        changed.source = Source::P2 { first: 0, last: 0 };
        tx.push(changed, &[f32::MAX, 0.0]);
        tx.flush();
        let mut frames = Vec::new();
        let mut values = Vec::new();
        tx.history
            .replay(
                2 * BLOCK_PAIRS as u64..2 * BLOCK_PAIRS as u64 + 3,
                |frame, samples| {
                    frames.push(frame);
                    values.extend(samples.iter().map(|sample| sample.to_bits()));
                },
            )
            .unwrap();
        assert_eq!(
            values,
            iq.into_iter()
                .chain([f32::MAX, 0.0])
                .map(f32::to_bits)
                .collect::<Vec<_>>()
        );
        assert!(frames[0].input.boundary && !frames[1].input.boundary);
        assert_eq!(frames[0].input.gap, Some(Gap::P2SequenceReset));
        assert_eq!(frames[1].input.gap, None);
        assert!(frames.iter().all(
            |frame| frame.input.stream.generation == 2 && frame.input.stream.rate_hz == 192_000
        ));
        assert_eq!(frames[1].input.source, Source::P2 { first: 0, last: 0 });
    }

    #[test]
    fn p2_sequences_preserve_wrap_duplicates_loss_and_observed_reset() {
        let mut seq = P2Sequence::default();
        let at = Instant::now();
        assert_eq!(seq.observe(u32::MAX, at), Ok(None));
        assert_eq!(seq.observe(0, at), Ok(None));
        assert_eq!(seq.observe(0, at), Err(()));
        assert_eq!(seq.observe(u32::MAX, at), Err(()));
        assert_eq!(seq.observe(120, at), Ok(Some(Gap::P2MissingPackets(119))));
        assert_eq!(
            seq.observe(0, at + Duration::from_secs(1)),
            Ok(Some(Gap::P2SequenceReset))
        );
        assert_eq!(seq.observe(1, at + Duration::from_secs(1)), Ok(None));
    }

    #[test]
    fn trial_storage_reserves_five_seconds_within_the_fixed_capacity() {
        let tx = Publisher::with_blocks(TRIAL_PAIRS / BLOCK_PAIRS).unwrap();
        assert_eq!(tx.history.slots.len() * BLOCK_PAIRS, 384_000 * 5);
        assert!(tx.history.storage_bytes() <= MEMORY_CEILING);
    }
}
