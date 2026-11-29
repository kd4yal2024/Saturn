//! Opt-in host-side RX timing. Each producer uses one try-lock and drops a
//! diagnostic event on contention. Export runs on a separate thread.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
#[cfg(feature = "managed-puresignal")]
use std::{
    fs::OpenOptions,
    io::{BufWriter, Write},
    path::PathBuf,
};

const CAPACITY: usize = 4096;
const AFTER_INCIDENT: usize = 512;

struct Event {
    stage: &'static str,
    at_us: u64,
    duration_us: u64,
    epoch: u64,
    iq_position: u64,
    detail: u64,
    tid: u32,
}

struct Ring {
    events: VecDeque<Event>,
    after_incident: Option<usize>,
}

#[derive(Debug)]
pub(crate) struct Trace {
    origin: Instant,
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
        let path = PathBuf::from(directory)
            .join(format!("rx-audio-{}-{backend:?}.json", std::process::id()));
        let trace = Arc::new(Self {
            origin: Instant::now(),
            ring: Arc::new(Mutex::new(Ring {
                events: VecDeque::with_capacity(CAPACITY),
                after_incident: None,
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
                    let Ok(mut ring) = ring.try_lock() else { continue };
                    if ring.after_incident != Some(0) && !finished {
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
                            writeln!(writer, concat!(
                                "{{\"schema\":\"saturn-rx-audio-host-v1\",",
                                "\"pid\":{},\"backend\":\"{:?}\",",
                                "\"clock\":\"host monotonic microseconds from session trace start\",",
                                "\"iq_position_scope\":\"latest input block anchor, no filter group-delay correction\",",
                                "\"trace_contention_drops\":{},\"events\":[",
                            ), std::process::id(), backend, dropped.load(Ordering::Relaxed))?;
                            for (index, event) in events.iter().enumerate() {
                                if index > 0 {
                                    writeln!(writer, ",")?;
                                }
                                write!(writer, concat!(
                                    "{{\"stage\":\"{}\",\"at_us\":{},\"duration_us\":{},",
                                    "\"epoch\":{},\"iq_position\":{},\"detail\":{},\"tid\":{}}}",
                                ),
                                    event.stage, event.at_us, event.duration_us, event.epoch,
                                    event.iq_position, event.detail, event.tid)?;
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
        });
        if let Some(after) = ring.after_incident.as_mut() {
            *after -= 1;
        } else if incident {
            ring.after_incident = Some(AFTER_INCIDENT);
        }
    }
}

#[cfg(target_os = "linux")]
thread_local! {
    static TID: u32 = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
}
