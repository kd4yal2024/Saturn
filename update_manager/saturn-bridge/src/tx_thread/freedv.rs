//! FreeDV 700D through the system Codec2 library. Codec and rate conversion
//! run on normal-priority workers. Radio threads only move bounded PCM blocks.
use std::{
    ffi::{c_int, c_void, CStr},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

const RATE: u32 = 48_000;
const FACTOR: usize = 6;
const RATIO_RATE: c_int = (RATE as usize / FACTOR) as c_int;
const MODE_700D: c_int = 7;
const SYNC_UNSYNC: c_int = 0;
const PCM_BLOCK: usize = 512;
const FRAME: usize = 1280;
const TX_FRAME_BLOCKS: usize = FRAME * FACTOR / PCM_BLOCK;
const TX_OUTPUT_CAPACITY: usize = 4;
const MAX_FRAME: usize = 2048;
const TAPS: usize = 97;
const FRAME_AGE: Duration = Duration::from_millis(275);
const TX_FRAME_START_AGE: Duration = Duration::from_millis(240);

type Count = unsafe extern "C" fn(*mut c_void) -> c_int;
type Audio = unsafe extern "C" fn(*mut c_void, *mut i16, *mut i16);

struct Api {
    open: unsafe extern "C" fn(c_int) -> *mut c_void,
    close: unsafe extern "C" fn(*mut c_void),
    speech_rate: Count,
    modem_rate: Count,
    speech_samples: Count,
    max_speech_samples: Count,
    tx_samples: Count,
    nominal_samples: Count,
    max_modem_samples: Count,
    nin: Count,
    tx: Audio,
    rx: unsafe extern "C" fn(*mut c_void, *mut i16, *mut i16) -> c_int,
    stats: unsafe extern "C" fn(*mut c_void, *mut c_int, *mut f32),
    squelch: unsafe extern "C" fn(*mut c_void, bool),
    set_sync: unsafe extern "C" fn(*mut c_void, c_int),
}

impl Api {
    fn get() -> Option<&'static Self> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| {
            [c"libcodec2.so.1.2", c"libcodec2.so.1.0"]
                .into_iter()
                .find_map(Self::load)
        })
        .as_ref()
    }

    fn load(path: &CStr) -> Option<Self> {
        unsafe {
            let handle = libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if handle.is_null() {
                return None;
            }
            macro_rules! load {
                ($symbol:literal, $signature:ty) => {{
                    let address = libc::dlsym(handle, concat!($symbol, "\0").as_ptr().cast());
                    if address.is_null() {
                        libc::dlclose(handle);
                        return None;
                    }
                    // The symbols below use the signatures in freedv_api.h.
                    std::mem::transmute::<*mut c_void, $signature>(address)
                }};
            }
            // Keep a successful library handle resident for the process lifetime.
            Some(Self {
                open: load!("freedv_open", unsafe extern "C" fn(c_int) -> *mut c_void),
                close: load!("freedv_close", unsafe extern "C" fn(*mut c_void)),
                speech_rate: load!("freedv_get_speech_sample_rate", Count),
                modem_rate: load!("freedv_get_modem_sample_rate", Count),
                speech_samples: load!("freedv_get_n_speech_samples", Count),
                max_speech_samples: load!("freedv_get_n_max_speech_samples", Count),
                tx_samples: load!("freedv_get_n_tx_modem_samples", Count),
                nominal_samples: load!("freedv_get_n_nom_modem_samples", Count),
                max_modem_samples: load!("freedv_get_n_max_modem_samples", Count),
                nin: load!("freedv_nin", Count),
                tx: load!("freedv_tx", Audio),
                rx: load!(
                    "freedv_rx",
                    unsafe extern "C" fn(*mut c_void, *mut i16, *mut i16) -> c_int
                ),
                stats: load!(
                    "freedv_get_modem_stats",
                    unsafe extern "C" fn(*mut c_void, *mut c_int, *mut f32)
                ),
                squelch: load!(
                    "freedv_set_squelch_en",
                    unsafe extern "C" fn(*mut c_void, bool)
                ),
                set_sync: load!("freedv_set_sync", unsafe extern "C" fn(*mut c_void, c_int)),
            })
        }
    }
}

struct Modem {
    api: &'static Api,
    state: *mut c_void,
}
impl Modem {
    fn open() -> Option<Self> {
        let api = Api::get()?;
        let state = unsafe { (api.open)(MODE_700D) };
        if state.is_null() {
            return None;
        }
        let modem = Self { api, state };
        unsafe {
            if (api.speech_rate)(state) != RATIO_RATE
                || (api.modem_rate)(state) != RATIO_RATE
                || (api.speech_samples)(state) != FRAME as c_int
                || (api.tx_samples)(state) != FRAME as c_int
                || (api.nominal_samples)(state) != FRAME as c_int
                || !(FRAME as c_int..=MAX_FRAME as c_int).contains(&(api.max_speech_samples)(state))
                || !(FRAME as c_int..=MAX_FRAME as c_int).contains(&(api.max_modem_samples)(state))
            {
                return None;
            }
            (api.squelch)(state, true);
        }
        Some(modem)
    }

    fn encode(&mut self, speech: &mut [i16; FRAME]) -> [i16; FRAME] {
        let mut output = [0; FRAME];
        unsafe { (self.api.tx)(self.state, output.as_mut_ptr(), speech.as_mut_ptr()) };
        output
    }

    fn nin(&self) -> Option<usize> {
        let count = usize::try_from(unsafe { (self.api.nin)(self.state) }).ok()?;
        (1..=MAX_FRAME).contains(&count).then_some(count)
    }

    fn reacquire_sync(&mut self) {
        unsafe { (self.api.set_sync)(self.state, SYNC_UNSYNC) };
    }

    fn decode(
        &mut self,
        input: &mut [i16],
        output: &mut [i16; MAX_FRAME],
    ) -> Option<(usize, bool, f32)> {
        if self.nin()? != input.len() {
            return None;
        }
        let mut sync = 0;
        let mut snr = 0.0;
        let count = unsafe {
            let count = (self.api.rx)(self.state, output.as_mut_ptr(), input.as_mut_ptr());
            (self.api.stats)(self.state, &mut sync, &mut snr);
            count
        };
        let count = usize::try_from(count).ok().filter(|n| *n <= MAX_FRAME)?;
        Some((if sync == 0 { 0 } else { count }, sync != 0, snr))
    }
}
impl Drop for Modem {
    fn drop(&mut self) {
        unsafe { (self.api.close)(self.state) };
    }
}

pub(super) fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| Modem::open().is_some())
}

// Same linear-phase low-pass for anti-aliasing and reconstruction. Keep
// history and phase across media blocks and modem frames.
fn coefficients() -> &'static [f32; TAPS] {
    static COEFFICIENTS: OnceLock<[f32; TAPS]> = OnceLock::new();
    COEFFICIENTS.get_or_init(|| {
        let cutoff = 3300.0 / f64::from(RATE);
        let taps = std::array::from_fn(|i| {
            let offset = i as f64 - (TAPS / 2) as f64;
            let angle = std::f64::consts::TAU * cutoff * offset;
            let sinc = if i == TAPS / 2 {
                1.0
            } else {
                angle.sin() / angle
            };
            let window = 0.54 - 0.46 * (std::f64::consts::TAU * i as f64 / (TAPS - 1) as f64).cos();
            (2.0 * cutoff * sinc * window) as f32
        });
        let sum = taps.iter().sum::<f32>();
        taps.map(|value| value / sum)
    })
}

struct Decimator {
    history: [f32; TAPS],
    cursor: usize,
    phase: usize,
}
impl Default for Decimator {
    fn default() -> Self {
        Self {
            history: [0.0; TAPS],
            cursor: 0,
            phase: 0,
        }
    }
}
impl Decimator {
    fn sample(&mut self, value: f32) -> Option<i16> {
        self.history[self.cursor] = value;
        self.cursor = (self.cursor + 1) % TAPS;
        self.phase = (self.phase + 1) % FACTOR;
        if self.phase != 0 {
            return None;
        }
        let result = coefficients()
            .iter()
            .zip(
                self.history[self.cursor..]
                    .iter()
                    .chain(&self.history[..self.cursor]),
            )
            .map(|(coefficient, sample)| coefficient * sample)
            .sum::<f32>();
        Some((result * 32_768.0).clamp(-32_768.0, 32_767.0) as i16)
    }
}

#[derive(Default)]
struct Interpolator {
    history: [f32; TAPS.div_ceil(FACTOR)],
}
impl Interpolator {
    fn expand(&mut self, input: &[i16]) -> Box<[f32]> {
        let mut output = Vec::with_capacity(input.len() * FACTOR);
        for value in input {
            self.history.rotate_right(1);
            self.history[0] = f32::from(*value) / 32_768.0;
            for phase in 0..FACTOR {
                let sample = coefficients()[phase..]
                    .iter()
                    .step_by(FACTOR)
                    .zip(self.history.iter())
                    .map(|(coefficient, value)| coefficient * value)
                    .sum::<f32>();
                output.push((sample * FACTOR as f32).clamp(-1.0, 1.0));
            }
        }
        output.into_boxed_slice()
    }
}

struct Pcm {
    samples: [f32; PCM_BLOCK],
    count: usize,
    epoch: u64,
    observed: Instant,
}

struct Wave {
    samples: Box<[f32]>,
    offset: usize,
    produced: Instant,
    epoch: u64,
}

impl Wave {
    fn new(samples: Box<[f32]>, epoch: u64) -> Self {
        Self {
            samples,
            offset: 0,
            produced: Instant::now(),
            epoch,
        }
    }

    fn read(&mut self, out: &mut [f32]) -> usize {
        let available = &self.samples[self.offset..];
        let count = available.len().min(out.len());
        out[..count].copy_from_slice(&available[..count]);
        self.offset += count;
        count
    }

    fn drained(&self) -> bool {
        self.offset == self.samples.len()
    }
}

pub(super) struct Encoder {
    input: SyncSender<Pcm>,
    playout: TxPlayout,
}

struct TxPlayout {
    output: Receiver<Wave>,
    wave: Option<Wave>,
    blocks_left: usize,
    started: bool,
}

impl TxPlayout {
    fn new(output: Receiver<Wave>) -> Self {
        Self {
            output,
            wave: None,
            blocks_left: 0,
            started: false,
        }
    }

    fn take(&mut self, now: Instant) -> Option<[f32; PCM_BLOCK]> {
        let mut output = [0.0; PCM_BLOCK];
        if self.blocks_left == 0 {
            // Choose a whole frame at the playout boundary. Once it starts,
            // finish it even if the queue age limit passes in the meantime.
            self.wave = None;
            for _ in 0..TX_OUTPUT_CAPACITY {
                match self.output.try_recv() {
                    Ok(wave)
                        if now.saturating_duration_since(wave.produced) <= TX_FRAME_START_AGE =>
                    {
                        self.wave = Some(wave);
                        break;
                    }
                    Ok(_) => {}
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return None,
                }
            }
            self.started |= self.wave.is_some();
            if !self.started {
                return Some(output);
            }
            // A gap beyond the reserve occupies a whole modem slot, keeping
            // the output clock aligned when fresh speech is ready again.
            self.blocks_left = TX_FRAME_BLOCKS;
        }
        if let Some(wave) = self.wave.as_mut() {
            wave.read(&mut output);
        }
        self.blocks_left -= 1;
        Some(output)
    }
}

impl Encoder {
    pub(super) fn start() -> Option<Self> {
        let (input, speech) = sync_channel::<Pcm>(16);
        let (encoded, output) = sync_channel(TX_OUTPUT_CAPACITY);
        std::thread::Builder::new()
            .name("saturn-freedv-tx".into())
            .spawn(move || {
                let Some(mut modem) = Modem::open() else {
                    return;
                };
                let mut decimator = Decimator::default();
                let mut interpolator = Interpolator::default();
                let mut frame = [0; FRAME];
                let mut used = 0;
                let mut primed = false;
                while let Ok(block) = speech.recv() {
                    if block.observed.elapsed() > Duration::from_millis(150) {
                        return;
                    }
                    if !primed {
                        // Start with valid modem output while speech fills
                        // the encoder, plus one frame (160 ms) of jitter reserve.
                        for _ in 0..2 {
                            let lead = modem.encode(&mut [0; FRAME]);
                            if encoded
                                .try_send(Wave::new(interpolator.expand(&lead), 0))
                                .is_err()
                            {
                                return;
                            }
                        }
                        primed = true;
                    }
                    for sample in &block.samples[..block.count] {
                        if let Some(pcm) = decimator.sample(*sample) {
                            frame[used] = pcm;
                            used += 1;
                            if used == FRAME {
                                let wave = modem.encode(&mut frame);
                                if encoded
                                    .try_send(Wave::new(interpolator.expand(&wave), 0))
                                    .is_err()
                                {
                                    return; // A stalled TX owner cannot accumulate audio.
                                }
                                used = 0;
                            }
                        }
                    }
                }
            })
            .ok()?;
        Some(Self {
            input,
            playout: TxPlayout::new(output),
        })
    }

    pub(super) fn offer(&self, speech: &[f32], observed: Instant) -> bool {
        let mut samples = [0.0; PCM_BLOCK];
        let Some(target) = samples.get_mut(..speech.len()) else {
            return false;
        };
        target.copy_from_slice(speech);
        self.input
            .try_send(Pcm {
                samples,
                count: speech.len(),
                epoch: 0,
                observed,
            })
            .is_ok()
    }

    pub(super) fn take(&mut self) -> Option<[f32; PCM_BLOCK]> {
        self.playout.take(Instant::now())
    }
}

struct Listener {
    client: u64,
    input: SyncSender<Pcm>,
    output: Receiver<Wave>,
    wave: Option<Wave>,
}

#[derive(Default)]
pub(super) struct Receive {
    epoch: Arc<AtomicU64>,
    client: AtomicU64,
    compatible: AtomicBool,
    listener: Mutex<Option<Listener>>,
    status: Arc<Mutex<(u64, bool, f32)>>,
}

impl Receive {
    pub(super) fn reset(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn listening(&self) -> bool {
        self.compatible.load(Ordering::Acquire) && self.client.load(Ordering::Acquire) != 0
    }

    pub(super) fn compatible(&self, value: bool) {
        if self.compatible.swap(value, Ordering::AcqRel) != value {
            self.reset();
        }
    }

    pub(super) fn listen(&self, client: u64) -> bool {
        let mut listener = self
            .listener
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if listener
            .as_ref()
            .is_some_and(|active| active.client == client)
        {
            return true;
        }
        self.reset();
        let (input, audio) = sync_channel::<Pcm>(16);
        let (decoded, output) = sync_channel(2);
        let epoch = self.epoch.clone();
        let worker_status = self.status.clone();
        if std::thread::Builder::new()
            .name("saturn-freedv-rx".into())
            .spawn(move || {
                let Some(mut modem) = Modem::open() else {
                    return;
                };
                let mut decimator = Decimator::default();
                let mut interpolator = Interpolator::default();
                let mut modem_pcm = [0; MAX_FRAME];
                let mut speech = [0; MAX_FRAME];
                let mut used = 0;
                let mut current = epoch.load(Ordering::Acquire);
                while let Ok(block) = audio.recv() {
                    if block.epoch != epoch.load(Ordering::Acquire) {
                        continue;
                    }
                    if current != block.epoch {
                        modem.reacquire_sync();
                        current = block.epoch;
                        decimator = Decimator::default();
                        interpolator = Interpolator::default();
                        used = 0;
                    }
                    let Some(mut nin) = modem.nin() else { return };
                    for sample in &block.samples[..block.count] {
                        if let Some(pcm) = decimator.sample(*sample) {
                            modem_pcm[used] = pcm;
                            used += 1;
                            if used == nin {
                                let Some((count, sync, snr)) =
                                    modem.decode(&mut modem_pcm[..nin], &mut speech)
                                else {
                                    return;
                                };
                                *worker_status.lock().unwrap_or_else(|p| p.into_inner()) =
                                    (current, sync, snr);
                                if count != 0
                                    && decoded
                                        .try_send(Wave::new(
                                            interpolator.expand(&speech[..count]),
                                            current,
                                        ))
                                        .is_err()
                                {
                                    // Invalidate queued playback and abandon this
                                    // partial frame rather than play a long backlog.
                                    let _ = epoch.compare_exchange(
                                        current,
                                        current.wrapping_add(1),
                                        Ordering::AcqRel,
                                        Ordering::Acquire,
                                    );
                                    break;
                                }
                                used = 0;
                                let Some(next) = modem.nin() else { return };
                                nin = next;
                            }
                        }
                    }
                }
            })
            .is_err()
        {
            return false;
        }
        *listener = Some(Listener {
            client,
            input,
            output,
            wave: None,
        });
        self.client.store(client, Ordering::Release);
        true
    }

    pub(super) fn stop(&self, client: u64) {
        let mut listener = self.listener.lock().unwrap_or_else(|p| p.into_inner());
        if listener
            .as_ref()
            .is_some_and(|active| active.client == client)
        {
            self.client.store(0, Ordering::Release);
            *listener = None;
            self.reset();
        }
    }

    pub(super) fn status(&self, client: u64) -> Option<(bool, f32)> {
        if self.client.load(Ordering::Acquire) != client {
            return None;
        }
        let (epoch, sync, snr) = *self.status.lock().unwrap_or_else(|p| p.into_inner());
        Some(if epoch == self.epoch.load(Ordering::Acquire) {
            (sync, snr)
        } else {
            (false, 0.0)
        })
    }

    // Run at the existing audio clock. 'stereo' and 'decoded' have the
    // same geometry. Unsynchronized or late playback is zero-filled.
    pub(super) fn audio(&self, rate: u32, stereo: &[f32], decoded: &mut [f32]) -> Option<u64> {
        let client = self.client.load(Ordering::Acquire);
        if client == 0 || !self.compatible.load(Ordering::Acquire) {
            return None;
        }
        let Ok(mut listener) = self.listener.try_lock() else {
            // Drop a discontinuity rather than route raw modem audio.
            self.reset();
            return Some(client);
        };
        let active = listener.as_mut()?;
        let epoch = self.epoch.load(Ordering::Acquire);
        if !self.compatible.load(Ordering::Acquire) {
            return None;
        }
        if rate != RATE {
            self.reset();
            return Some(active.client);
        }
        for (source, dest) in stereo
            .chunks(PCM_BLOCK * 2)
            .zip(decoded.chunks_mut(PCM_BLOCK * 2))
        {
            let mut samples = [0.0; PCM_BLOCK];
            for (sample, channels) in samples.iter_mut().zip(source.chunks_exact(2)) {
                *sample = channels[0];
            }
            let count = source.len() / 2;
            match active.input.try_send(Pcm {
                samples,
                count,
                epoch,
                observed: Instant::now(),
            }) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    self.reset();
                    decoded.fill(0.0);
                    return Some(active.client);
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.client.store(0, Ordering::Release);
                    *listener = None;
                    self.reset();
                    return None;
                }
            }
            let mut mono = [0.0; PCM_BLOCK];
            let mut used = 0;
            while used < count {
                if active.wave.is_none() {
                    active.wave = active.output.try_recv().ok();
                }
                let Some(wave) = &mut active.wave else { break };
                if wave.epoch == epoch && wave.produced.elapsed() <= FRAME_AGE {
                    used += wave.read(&mut mono[used..count]);
                    if !wave.drained() {
                        break;
                    }
                }
                active.wave = None;
            }
            for (channels, sample) in dest.chunks_exact_mut(2).zip(mono) {
                channels.fill(sample);
            }
        }
        Some(active.client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tx_wave(value: f32, produced: Instant) -> Wave {
        Wave {
            samples: Box::new([value; FRAME * FACTOR]),
            offset: 0,
            produced,
            epoch: 0,
        }
    }

    #[test]
    fn tx_reserve_absorbs_repeated_jitter_without_splicing_modem_frames() {
        let (send, receive) = sync_channel(TX_OUTPUT_CAPACITY);
        let mut playout = TxPlayout::new(receive);
        let start = Instant::now();
        let frame_ms = (FRAME * FACTOR) as u64 * 1000 / u64::from(RATE);
        let mut arrivals = [0, 0, 25, 125, 30, 145, 90, 0]
            .into_iter()
            .enumerate()
            .map(|(i, jitter)| (i + 1, (i.saturating_sub(1) as u64) * frame_ms + jitter))
            .peekable();
        for block in 0..8 * TX_FRAME_BLOCKS {
            let elapsed_ms = (block * PCM_BLOCK) as u64 * 1000 / u64::from(RATE);
            let now = start + Duration::from_millis(elapsed_ms);
            while let Some((frame, arrival)) = arrivals.next_if(|(_, ms)| *ms <= elapsed_ms) {
                send.try_send(tx_wave(
                    frame as f32,
                    start + Duration::from_millis(arrival),
                ))
                .unwrap();
            }
            let expected = (block / TX_FRAME_BLOCKS + 1) as f32;
            assert_eq!(playout.take(now), Some([expected; PCM_BLOCK]));
        }
    }

    #[test]
    fn tx_discards_expired_frames_and_resumes_at_a_frame_boundary() {
        let (send, receive) = sync_channel(TX_OUTPUT_CAPACITY);
        let mut playout = TxPlayout::new(receive);
        let start = Instant::now();
        send.try_send(tx_wave(0.5, start)).unwrap();
        assert_eq!(
            playout.take(start + TX_FRAME_START_AGE),
            Some([0.5; PCM_BLOCK]),
        );
        let late = start + TX_FRAME_START_AGE + Duration::from_millis(160);
        for _ in 1..TX_FRAME_BLOCKS {
            assert_eq!(playout.take(late), Some([0.5; PCM_BLOCK]));
        }
        send.try_send(tx_wave(0.5, start)).unwrap();
        assert_eq!(playout.take(late), Some([0.0; PCM_BLOCK]));
        send.try_send(tx_wave(0.75, late)).unwrap();
        for _ in 1..TX_FRAME_BLOCKS {
            assert_eq!(playout.take(late), Some([0.0; PCM_BLOCK]));
        }
        for _ in 0..TX_FRAME_BLOCKS {
            assert_eq!(playout.take(late), Some([0.75; PCM_BLOCK]));
        }
        drop(send);
        assert!(playout.take(late).is_none());
    }

    #[test]
    #[ignore = "requires the system Codec2 1.0 or 1.2 library"]
    fn codec2_700d_loopback_through_saturn_rate_conversion() {
        let mut tx = Modem::open().expect("install the Codec2 runtime library");
        let mut rx = Modem::open().unwrap();
        let mut modem_up = Interpolator::default();
        let mut modem_down = Decimator::default();
        let mut pcm = Vec::new();
        let mut decoded = [0; MAX_FRAME];
        let mut heard = 0;
        let mut sync = false;
        for frame in 0..25 {
            let mut speech = std::array::from_fn(|i| {
                let t = (frame * FRAME + i) as f32 / RATIO_RATE as f32;
                let phase = std::f32::consts::TAU * 130.0 * t;
                let envelope = (std::f32::consts::TAU * 2.5 * t).sin().abs();
                (8000.0 * envelope * (phase.sin() + 0.4 * (3.0 * phase).sin())) as i16
            });
            let waveform = modem_up.expand(&tx.encode(&mut speech));
            assert!(waveform.iter().any(|v| v.abs() > 0.01));
            pcm.extend(
                waveform
                    .iter()
                    .filter_map(|sample| modem_down.sample(*sample)),
            );
            while pcm.len() >= rx.nin().unwrap() {
                let nin = rx.nin().unwrap();
                let (count, locked, _) = rx.decode(&mut pcm[..nin], &mut decoded).unwrap();
                sync |= locked;
                heard += decoded[..count]
                    .iter()
                    .filter(|&&v| v.unsigned_abs() > 100)
                    .count();
                pcm.drain(..nin);
            }
        }
        assert!(sync, "700D must synchronize after resampling");
        assert!(
            heard > 3000,
            "synchronized RX must produce non-silent speech"
        );

        rx.reacquire_sync();
        let nin = rx.nin().unwrap();
        let (count, sync, _) = rx.decode(&mut vec![0; nin], &mut decoded).unwrap();
        assert_eq!(count, 0);
        assert!(!sync);
    }

    #[test]
    fn retune_discards_old_receive_audio_without_exposing_modem_audio() {
        let service = Receive::default();
        let (input, _receiver) = sync_channel(4);
        let (sender, output) = sync_channel(2);
        *service.listener.lock().unwrap() = Some(Listener {
            client: 9,
            input,
            output,
            wave: None,
        });
        service.client.store(9, Ordering::Release);
        service.compatible(true);
        sender
            .try_send(Wave::new(
                Box::new([0.3; PCM_BLOCK]),
                service.epoch.load(Ordering::Acquire),
            ))
            .ok()
            .unwrap();
        let mut decoded = [0.0; PCM_BLOCK * 2];
        assert_eq!(
            service.audio(RATE, &[0.8; PCM_BLOCK * 2], &mut decoded),
            Some(9)
        );
        assert_eq!(decoded, [0.3; PCM_BLOCK * 2]);
        sender
            .try_send(Wave::new(
                Box::new([0.5; PCM_BLOCK]),
                service.epoch.load(Ordering::Acquire),
            ))
            .ok()
            .unwrap();
        service.reset();
        decoded.fill(0.0);
        assert_eq!(
            service.audio(RATE, &[0.8; PCM_BLOCK * 2], &mut decoded),
            Some(9)
        );
        assert_eq!(decoded, [0.0; PCM_BLOCK * 2]);
        service.compatible(false);
        assert!(!service.listening());
        assert_eq!(service.status(9), Some((false, 0.0)));
        assert_eq!(
            service.audio(RATE, &[0.8; PCM_BLOCK * 2], &mut decoded),
            None
        );
        service.compatible(true);
        assert!(service.listening());
        service.stop(9);
        assert!(!service.listening());
    }

    #[test]
    fn decoder_exit_restores_ordinary_audio_and_clears_listening_status() {
        let service = Receive::default();
        let (input, receiver) = sync_channel(1);
        let (_, output) = sync_channel(1);
        *service.listener.lock().unwrap() = Some(Listener {
            client: 9,
            input,
            output,
            wave: None,
        });
        service.client.store(9, Ordering::Release);
        service.compatible(true);
        drop(receiver);

        let mut decoded = [0.0; PCM_BLOCK * 2];
        assert_eq!(
            service.audio(RATE, &[0.8; PCM_BLOCK * 2], &mut decoded),
            None
        );
        assert_eq!(service.status(9), None);
        assert!(!service.listening());
    }
}
