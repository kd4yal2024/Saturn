//! Streaming 48 kHz stereo PCM to 12 kHz mono or stereo. Keep the delay
//! line on the media client so a join cannot expose another listener's tail.
use std::sync::OnceLock;

const FACTOR: usize = 4;
const DELAY: usize = 144;
const TAPS: usize = 2 * DELAY + 1;

// Symmetric Blackman-windowed sinc, 5.5 kHz cutoff. The transition from
// 5 to 6 kHz ends at the new Nyquist frequency. Group delay is 3 ms.
fn coefficients() -> &'static [f32; TAPS] {
    static FILTER: OnceLock<[f32; TAPS]> = OnceLock::new();
    FILTER.get_or_init(|| {
        let taps: [f64; TAPS] = std::array::from_fn(|i| {
            let x = i as f64 - DELAY as f64;
            let a = std::f64::consts::TAU * (5_500.0 / 48_000.0) * x;
            let sinc = if i == DELAY { 1.0 } else { a.sin() / a };
            let w = std::f64::consts::PI * x / DELAY as f64;
            sinc * (0.42 + 0.5 * w.cos() + 0.08 * (2.0 * w).cos())
        });
        let sum: f64 = taps.iter().sum();
        taps.map(|tap| (tap / sum) as f32)
    })
}

#[derive(Debug)]
struct DelayLine {
    // Mirror the ring to make each convolution contiguous.
    samples: [f32; TAPS * 2],
}

impl DelayLine {
    fn push(&mut self, pos: usize, sample: f32) {
        self.samples[pos] = sample;
        self.samples[pos + TAPS] = sample;
    }

    fn filtered(&self, pos: usize, taps: &[f32; TAPS]) -> f32 {
        let window = &self.samples[pos..pos + TAPS];
        let mut sum = window[DELAY] * taps[DELAY];
        for i in 0..DELAY {
            sum += (window[i] + window[2 * DELAY - i]) * taps[i];
        }
        sum
    }
}

#[derive(Debug)]
pub(super) struct WanPcm {
    lines: [DelayLine; 2],
    pos: usize,
    phase: usize,
    channels: u32,
    digital: bool,
    stamp: Option<super::RxMediaStamp>,
    next_frame: u64,
}

impl WanPcm {
    pub(super) fn convert(
        state: &mut Option<Box<Self>>,
        input: &[f32],
        channels: u32,
        digital: bool,
        stamp: &Option<super::RxMediaStamp>,
        frame: u64,
    ) -> Vec<f32> {
        // A missing publication, owner change, or source/profile switch
        // breaks continuity even when the socket is still the same.
        if state.as_ref().is_none_or(|s| {
            s.next_frame != frame
                || s.channels != channels
                || s.digital != digital
                || s.stamp != *stamp
        }) {
            *state = Some(Box::new(Self {
                lines: std::array::from_fn(|_| DelayLine {
                    samples: [0.0; TAPS * 2],
                }),
                pos: 0,
                phase: 0,
                channels,
                digital,
                stamp: stamp.clone(),
                next_frame: frame,
            }));
        }
        let stream = state.as_mut().unwrap();
        stream.next_frame = frame.wrapping_add(1);
        stream.process(input)
    }

    fn process(&mut self, input: &[f32]) -> Vec<f32> {
        let taps = coefficients();
        let mut out =
            Vec::with_capacity((input.len() / 2 + self.phase) / FACTOR * self.channels as usize);
        for pair in input.chunks_exact(2) {
            if self.channels == 1 {
                self.lines[0].push(self.pos, 0.5 * (pair[0] + pair[1]));
            } else {
                self.lines[0].push(self.pos, pair[0]);
                self.lines[1].push(self.pos, pair[1]);
            }
            self.pos = (self.pos + 1) % TAPS;
            self.phase += 1;
            if self.phase == FACTOR {
                self.phase = 0;
                for line in &self.lines[..self.channels as usize] {
                    out.push(line.filtered(self.pos, taps));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wan_pcm_filter_meets_passband_and_alias_limits() {
        let mut ripple = 0.0_f64;
        let mut stop = 0.0_f64;
        let taps = coefficients();
        // Linear-phase response about the centre tap, sampled every 5 Hz.
        for hz in (0..=24_000).step_by(5) {
            let w = std::f64::consts::TAU * f64::from(hz) / 48_000.0;
            let mut gain = f64::from(taps[DELAY]);
            for i in 1..=DELAY {
                gain += 2.0 * f64::from(taps[DELAY + i]) * (w * i as f64).cos();
            }
            let db = 20.0 * gain.abs().log10();
            if hz <= 5_000 {
                ripple = ripple.max(db.abs());
            } else if hz >= 6_000 {
                stop = stop.max(gain.abs());
            }
        }
        let stop_db = 20.0 * stop.log10();
        println!("WAN PCM max passband deviation {ripple:.5} dB, peak stopband {stop_db:.3} dB");
        assert!(ripple < 0.01);
        assert!(stop_db < -70.0);
    }

    #[test]
    fn wan_pcm_uneven_packets_match_continuous_stereo_and_mono() {
        let input: Vec<_> = (0..4096)
            .flat_map(|i| {
                let left = (i as f32 * 0.12).sin();
                [left, 0.0]
            })
            .collect();
        for channels in [1, 2] {
            let reference = WanPcm::convert(&mut None, &input, channels, false, &None, 1);
            assert_eq!(reference.len(), 1024 * channels as usize);
            let mut state = None;
            // 510 floats is a legal WDSP packet. Its 255 input frames
            // split a four-sample decimation period across packets.
            let mut actual = Vec::new();
            for (i, packet) in input.chunks(510).enumerate() {
                actual.extend(WanPcm::convert(
                    &mut state, packet, channels, false, &None, i as u64,
                ));
            }
            assert_eq!(actual, reference);
            if channels == 2 {
                assert!(actual.chunks_exact(2).all(|pair| pair[1] == 0.0));
                assert!(actual.iter().any(|&x| x > 0.99));
            } else {
                assert!(actual.iter().any(|&x| x > 0.49));
                assert!(actual.iter().all(|x| x.abs() < 0.51));
            }
        }
    }

    #[test]
    fn wan_pcm_discontinuity_or_digital_switch_forgets_previous_input() {
        for (next, digital, channels) in [(2, false, 1), (1, true, 1), (1, false, 2)] {
            let mut state = None;
            let _ = WanPcm::convert(&mut state, &[0.75; 510], 1, false, &None, 0);
            let result = WanPcm::convert(&mut state, &[0.0; 514], channels, digital, &None, next);
            assert_eq!(result, vec![0.0; 64 * channels as usize]);
        }
    }

    #[cfg(feature = "managed-puresignal")]
    #[test]
    fn wan_pcm_new_owner_epoch_forgets_previous_input() {
        use super::super::RxMediaStamp;
        use std::sync::{
            atomic::{AtomicU64, Ordering},
            Arc,
        };
        let mut state = None;
        let epoch = Arc::new(AtomicU64::new(1));
        let first = Some(RxMediaStamp::new(epoch.clone(), 1));
        let _ = WanPcm::convert(&mut state, &[0.75; 510], 1, false, &first, 0);
        epoch.store(2, Ordering::Release);
        let second = Some(RxMediaStamp::new(epoch, 2));
        let result = WanPcm::convert(&mut state, &[0.0; 514], 1, false, &second, 1);
        assert_eq!(result, vec![0.0; 64]);
    }
}
