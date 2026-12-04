//! Opt-in host-side RX timing. Each producer uses one try-lock and drops a
//! diagnostic event on contention. Export runs on a separate thread.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
#[cfg(feature = "managed-puresignal")]
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(feature = "managed-puresignal")]
use std::{
    fs::OpenOptions,
    io::{BufWriter, Write},
    path::PathBuf,
};

const CAPACITY: usize = 4096;
const AFTER_INCIDENT: usize = 512;
const SEAL_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(feature = "managed-puresignal")]
static NEXT_TRACE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ClientScope {
    pub(crate) client_id: u64,
    pub(crate) codec_generation: u64,
    pub(crate) owner_epoch: u64,
    pub(crate) codec: &'static str,
}

struct Event {
    stage: &'static str,
    at_us: u64,
    duration_us: u64,
    epoch: u64,
    iq_position: u64,
    detail: u64,
    tid: u32,
    scope: ClientScope,
}

struct Ring {
    events: VecDeque<Event>,
    after_incident: Option<usize>,
    seal_deadline: Option<Instant>,
}

#[derive(Debug)]
pub(crate) struct Trace {
    origin: Instant,
    pub(crate) trace_id: String,
    pub(crate) backend: String,
    automatic_seal: bool,
    ring: Arc<Mutex<Ring>>,
    dropped: Arc<AtomicU64>,
}

impl std::fmt::Debug for Ring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ring")
            .field("len", &self.events.len())
            .field("after_incident", &self.after_incident)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Anchor {
    pub(crate) trace: Arc<Trace>,
    pub(crate) iq_position: u64,
    pub(crate) stream_epoch: u64,
}

fn micros(duration: Duration) -> u64 {
    duration.as_micros().min(u128::from(u64::MAX)) as u64
}

impl Trace {
    #[cfg(test)]
    pub(crate) fn fixture(origin: Instant) -> Arc<Self> {
        Arc::new(Self {
            origin,
            trace_id: "a-b-1".into(),
            backend: "DirectXdma".into(),
            automatic_seal: true,
            ring: Arc::new(Mutex::new(Ring {
                events: VecDeque::with_capacity(CAPACITY),
                after_incident: None,
                seal_deadline: None,
            })),
            dropped: Arc::new(AtomicU64::new(0)),
        })
    }

    #[cfg(test)]
    pub(crate) fn fixture_events(&self) -> Vec<(&'static str, u64, ClientScope)> {
        self.ring
            .lock()
            .unwrap()
            .events
            .iter()
            .map(|event| (event.stage, event.detail, event.scope))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn fixture_seal_deadline(&self) -> Option<Instant> {
        self.ring.lock().unwrap().seal_deadline
    }

    #[cfg(all(test, feature = "managed-puresignal", not(saturn_bridge_stub_native)))]
    pub(crate) fn finish_fixture(&self) {
        // This test-only call runs on the stimulus client, never the owner.
        self.ring.lock().unwrap().after_incident = Some(0);
        std::thread::sleep(Duration::from_millis(60));
    }

    #[cfg(feature = "managed-puresignal")]
    pub(crate) fn start(
        backend: crate::config::RadioBackend,
    ) -> std::io::Result<Option<Arc<Self>>> {
        let Some(directory) = std::env::var_os("SATURN_RX_AUDIO_TRACE_DIR") else {
            return Ok(None);
        };
        let automatic_seal = match std::env::var("SATURN_RX_AUDIO_TRACE_MODE") {
            Ok(mode) if mode == "browser" => false,
            Ok(mode) if mode == "automatic" => true,
            Err(std::env::VarError::NotPresent) => true,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "SATURN_RX_AUDIO_TRACE_MODE must be automatic or browser",
                ));
            }
        };
        let capture_mode = if automatic_seal {
            "automatic"
        } else {
            "browser"
        };
        let trace_id = format!(
            "{:x}-{:x}-{:x}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            NEXT_TRACE_ID.fetch_add(1, Ordering::Relaxed)
        );
        let path = PathBuf::from(directory).join(format!("rx-audio-{trace_id}-{backend:?}.json"));
        let export_trace_id = trace_id.clone();
        let trace = Arc::new(Self {
            origin: Instant::now(),
            trace_id,
            backend: format!("{backend:?}"),
            automatic_seal,
            ring: Arc::new(Mutex::new(Ring {
                events: VecDeque::with_capacity(CAPACITY),
                after_incident: None,
                seal_deadline: None,
            })),
            dropped: Arc::new(AtomicU64::new(0)),
        });
        let weak = Arc::downgrade(&trace);
        let ring = trace.ring.clone();
        let dropped = trace.dropped.clone();
        std::thread::Builder::new()
            .name("rx-trace-export".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(40));
                    let finished = weak.strong_count() == 0;
                    let Ok(mut ring) = ring.try_lock() else {
                        continue
                    };
                    let deadline_reached = ring
                        .seal_deadline
                        .is_some_and(|deadline| Instant::now() >= deadline);
                    if ring.after_incident != Some(0) && !deadline_reached && !finished {
                        continue;
                    }
                    // Transfer the backing buffer to the exporter. Writers
                    // recognize a sealed ring and never reallocate it.
                    let events = std::mem::take(&mut ring.events);
                    ring.after_incident = Some(0);
                    drop(ring);
                    let result = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .and_then(|file| {
                            let mut writer = BufWriter::new(file);
                            writeln!(
                                writer,
                                concat!(
                                    "{{\"schema\":\"saturn-rx-audio-host-v2\",",
                                    "\"pid\":{},\"backend\":\"{:?}\",\"trace_id\":\"{}\",",
                                    "\"capture_mode\":\"{}\",",
                                    "\"clock\":\"host monotonic microseconds from session trace start\",",
                                    "\"iq_position_scope\":\"latest input block anchor, no filter group-delay correction\",",
                                    "\"trace_contention_drops\":{},\"events\":[",
                                ),
                                std::process::id(),
                                backend,
                                export_trace_id,
                                capture_mode,
                                dropped.load(Ordering::Relaxed)
                            )?;
                            for (index, event) in events.iter().enumerate() {
                                if index > 0 {
                                    writeln!(writer, ",")?;
                                }
                                write!(
                                    writer,
                                    concat!(
                                        "{{\"stage\":\"{}\",\"at_us\":{},\"duration_us\":{},",
                                        "\"epoch\":{},\"iq_position\":{},\"detail\":{},\"tid\":{},",
                                        "\"client_id\":{},\"codec_generation\":{},\"owner_epoch\":{},\"codec\":\"{}\"}}",
                                    ),
                                    event.stage,
                                    event.at_us,
                                    event.duration_us,
                                    event.epoch,
                                    event.iq_position,
                                    event.detail,
                                    event.tid,
                                    event.scope.client_id,
                                    event.scope.codec_generation,
                                    event.scope.owner_epoch,
                                    event.scope.codec
                                )?;
                            }
                            writeln!(writer, "]}}")?;
                            writer.flush()
                        });
                    if let Err(error) = result {
                        eprintln!("saturn-bridge: RX timing export {}: {error}", path.display());
                    }
                    break;
                }
            })?;
        Ok(Some(trace))
    }

    pub(crate) fn record(
        &self,
        stage: &'static str,
        at: Instant,
        duration: Duration,
        epoch: u64,
        iq_position: u64,
        detail: u64,
        incident: bool,
    ) {
        self.record_scoped(
            stage,
            at,
            duration,
            epoch,
            iq_position,
            detail,
            incident,
            ClientScope::default(),
        );
    }

    pub(crate) fn clock_us(&self, at: Instant) -> Option<u64> {
        at.checked_duration_since(self.origin).map(micros)
    }

    /// A browser incident requests a bounded post-incident window, even when
    /// audio has stopped producing events. This never runs filesystem I/O.
    pub(crate) fn request_seal(&self, at: Instant) -> Option<bool> {
        let Ok(mut ring) = self.ring.try_lock() else {
            return None;
        };
        if ring.after_incident == Some(0) {
            return Some(false);
        }
        ring.after_incident.get_or_insert(AFTER_INCIDENT);
        let deadline = at + SEAL_TIMEOUT;
        if ring.seal_deadline.is_none_or(|old| deadline < old) {
            ring.seal_deadline = Some(deadline);
        }
        Some(true)
    }

    pub(crate) fn record_scoped(
        &self,
        stage: &'static str,
        at: Instant,
        duration: Duration,
        epoch: u64,
        iq_position: u64,
        detail: u64,
        incident: bool,
        scope: ClientScope,
    ) {
        let Ok(mut ring) = self.ring.try_lock() else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if ring.after_incident == Some(0) {
            return;
        }
        if ring.events.len() == CAPACITY {
            ring.events.pop_front();
        }
        #[cfg(target_os = "linux")]
        let tid = TID.with(|tid| *tid);
        #[cfg(not(target_os = "linux"))]
        let tid = 0;
        ring.events.push_back(Event {
            stage,
            at_us: micros(at.saturating_duration_since(self.origin)),
            duration_us: micros(duration),
            epoch,
            iq_position,
            detail,
            tid,
            scope,
        });
        if let Some(after) = ring.after_incident.as_mut() {
            *after -= 1;
        } else if incident && self.automatic_seal {
            ring.after_incident = Some(AFTER_INCIDENT);
            ring.seal_deadline = Some(at + SEAL_TIMEOUT);
        }
    }
}

#[cfg(target_os = "linux")]
thread_local! {
    static TID: u32 = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_rejects_an_origin_from_a_future_session() {
        let now = Instant::now();
        let trace = Trace::fixture(now);
        assert_eq!(trace.clock_us(now - Duration::from_micros(1)), None);
        assert_eq!(trace.clock_us(now + Duration::from_micros(123)), Some(123));
    }

    #[test]
    fn remote_seal_has_a_deadline_without_subsequent_audio_events() {
        let now = Instant::now();
        let trace = Trace::fixture(now);
        assert_eq!(trace.request_seal(now), Some(true));
        assert_eq!(trace.fixture_seal_deadline(), Some(now + SEAL_TIMEOUT));
        trace.request_seal(now + Duration::from_millis(100));
        assert_eq!(trace.fixture_seal_deadline(), Some(now + SEAL_TIMEOUT));
        trace.ring.lock().unwrap().after_incident = Some(0);
        assert_eq!(trace.request_seal(now), Some(false));
    }

    #[test]
    fn browser_mode_keeps_rolling_through_early_host_incidents() {
        let now = Instant::now();
        let mut trace = Trace::fixture(now);
        Arc::get_mut(&mut trace).unwrap().automatic_seal = false;
        trace.record("dsp_stall", now, Duration::ZERO, 1, 2, 3, true);
        assert_eq!(trace.fixture_seal_deadline(), None);
        assert_eq!(trace.request_seal(now), Some(true));
        assert_eq!(trace.fixture_seal_deadline(), Some(now + SEAL_TIMEOUT));
    }

    #[test]
    fn contention_does_not_block_the_producer_or_claim_a_seal() {
        let now = Instant::now();
        let trace = Trace::fixture(now);
        let guard = trace.ring.lock().unwrap();
        trace.record("test", now, Duration::ZERO, 1, 2, 3, false);
        assert_eq!(trace.request_seal(now), None);
        drop(guard);
        assert_eq!(trace.dropped.load(Ordering::Relaxed), 1);
        assert!(trace.fixture_events().is_empty());
    }

    #[test]
    fn ring_is_bounded_and_retains_each_client_generation() {
        let now = Instant::now();
        let trace = Trace::fixture(now);
        for index in 0..(CAPACITY + 100) {
            trace.record_scoped(
                "audio_write_complete",
                now,
                Duration::ZERO,
                5,
                7,
                index as u64,
                false,
                ClientScope {
                    client_id: 8,
                    codec_generation: 9,
                    owner_epoch: 10,
                    codec: "opus",
                },
            );
        }
        let events = trace.fixture_events();
        assert_eq!(events.len(), CAPACITY);
        assert_eq!(events[0].1, 100);
        assert_eq!(events[0].2.client_id, 8);
        assert_eq!(events[0].2.codec_generation, 9);
        assert_eq!(events[0].2.owner_epoch, 10);
    }
}
